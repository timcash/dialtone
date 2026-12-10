package applogs

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"
)

func TestDialtoneAgentPathsAndRunIDPerOS(t *testing.T) {
	cases := []struct {
		goos       string
		makeRunDir func(home, localAppData string) string
		fileName   string
		runID      string
		legacyID   string
	}{
		{
			goos: "windows",
			makeRunDir: func(_, localAppData string) string {
				return filepath.Join(localAppData, "dialtone-agent", "logs")
			},
			fileName: "20261208T100000Z-agy-a1c3138c.log",
			runID:    "a1c3138c",
			legacyID: "t-win99",
		},
		{
			goos: "darwin",
			makeRunDir: func(home, _ string) string {
				return filepath.Join(home, ".dialtone-agent", "logs")
			},
			fileName: "20261208T100500Z-codex-30b803f3.log",
			runID:    "30b803f3",
			legacyID: "t-mac99",
		},
		{
			goos: "linux",
			makeRunDir: func(home, _ string) string {
				return filepath.Join(home, ".dialtone-agent", "logs")
			},
			fileName: "20261208T101000Z-claude-code-deadbeef.log",
			runID:    "deadbeef",
			legacyID: "t-lin99",
		},
	}

	spec, ok := ResolveApp("dialtone-agent")
	if !ok {
		t.Fatal("dialtone-agent not registered")
	}

	for _, tc := range cases {
		t.Run(tc.goos, func(t *testing.T) {
			home := t.TempDir()
			localAppData := filepath.Join(home, "AppData", "Local")
			appData := filepath.Join(home, "AppData", "Roaming")
			env := Env{
				GOOS:         tc.goos,
				HomeDir:      home,
				LocalAppData: localAppData,
				AppData:      appData,
			}

			runDir := tc.makeRunDir(home, localAppData)
			if err := os.MkdirAll(runDir, 0o755); err != nil {
				t.Fatal(err)
			}
			runFile := filepath.Join(runDir, tc.fileName)
			if err := os.WriteFile(runFile, []byte("2026-12-08T10:00:05Z run ok api_key=sk-test-secret1234567890abcdef\n"), 0o644); err != nil {
				t.Fatal(err)
			}

			// Legacy path rule must still work too.
			legacyDir := filepath.Join(home, ".dialtone", "plugins", "agent", "logs", tc.legacyID)
			if err := os.MkdirAll(legacyDir, 0o755); err != nil {
				t.Fatal(err)
			}
			legacyFile := filepath.Join(legacyDir, "combined.log")
			if err := os.WriteFile(legacyFile, []byte("2026-12-08T09:00:00Z legacy combined ok\n"), 0o644); err != nil {
				t.Fatal(err)
			}
			now := time.Now()
			_ = os.Chtimes(legacyFile, now.Add(-1*time.Hour), now.Add(-1*time.Hour))
			_ = os.Chtimes(runFile, now, now)

			// Newest log should find the new dialtone-agent run file.
			newest, err := FindNewestLog(env, spec)
			if err != nil || newest != runFile {
				t.Fatalf("FindNewestLog(%s) = %q, err=%v; want %q", tc.goos, newest, err, runFile)
			}

			// ExtractAgentRunID and MatchAgentRunID
			if got := ExtractAgentRunID(runFile); got != tc.runID {
				t.Fatalf("ExtractAgentRunID(%q) = %q, want %q", runFile, got, tc.runID)
			}
			if got := ExtractAgentRunID(legacyFile); got != tc.legacyID {
				t.Fatalf("ExtractAgentRunID(%q) = %q, want %q", legacyFile, got, tc.legacyID)
			}
			if !MatchAgentRunID(runFile, tc.runID) || !MatchAgentRunID(legacyFile, tc.legacyID) {
				t.Fatalf("MatchAgentRunID failed for %s", tc.goos)
			}

			// `dialtone logs dialtone-agent --file <run-id>` works for flat run files AND redacts secrets.
			var out, errBuf bytes.Buffer
			code := Run(context.Background(), env, Options{App: "dialtone-agent", File: tc.runID, Lines: 10}, &out, &errBuf)
			if code != 0 {
				t.Fatalf("dialtone-agent --file %s failed: code=%d stderr=%s", tc.runID, code, errBuf.String())
			}
			if !strings.Contains(out.String(), "run ok") {
				t.Fatalf("expected run ok in output: %q", out.String())
			}
			if strings.Contains(out.String(), "sk-test-secret1234567890abcdef") || !strings.Contains(out.String(), "[redacted]") {
				t.Fatalf("redaction failed for dialtone-agent --file: %q", out.String())
			}

			// Legacy `dialtone logs dialtone-agent --file <legacy-id>` still works.
			out.Reset()
			errBuf.Reset()
			code = Run(context.Background(), env, Options{App: "dialtone-agent", File: tc.legacyID, Lines: 10}, &out, &errBuf)
			if code != 0 || !strings.Contains(out.String(), "legacy combined ok") {
				t.Fatalf("legacy --file %s failed: code=%d out=%q err=%q", tc.legacyID, code, out.String(), errBuf.String())
			}
		})
	}
}

func TestAntigravityLinuxAndAgyJobsPaths(t *testing.T) {
	home := t.TempDir()
	envLinux := Env{GOOS: "linux", HomeDir: home}

	// Antigravity Linux logs
	agDir := filepath.Join(home, ".config", "Antigravity", "logs", "20261208T100000")
	if err := os.MkdirAll(agDir, 0o755); err != nil {
		t.Fatal(err)
	}
	agLog := filepath.Join(agDir, "main.log")
	if err := os.WriteFile(agLog, []byte("2026-12-08T10:00:00Z antigravity linux ok\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	agSpec, ok := ResolveApp("antigravity")
	if !ok {
		t.Fatal("antigravity not registered")
	}
	gotAg, err := FindNewestLog(envLinux, agSpec)
	if err != nil || gotAg != agLog {
		t.Fatalf("antigravity linux FindNewestLog = %q err=%v want %q", gotAg, err, agLog)
	}

	// agy-jobs on Windows, Darwin, Linux
	for _, goos := range []string{"windows", "darwin", "linux"} {
		h := t.TempDir()
		env := Env{GOOS: goos, HomeDir: h, LocalAppData: filepath.Join(h, "Local"), AppData: filepath.Join(h, "Roaming")}
		jobDir := filepath.Join(h, "agy-jobs", "gb131-test")
		if err := os.MkdirAll(jobDir, 0o755); err != nil {
			t.Fatal(err)
		}
		f1 := filepath.Join(jobDir, "agy-run1.log")
		f2 := filepath.Join(jobDir, "worker.out")
		f3 := filepath.Join(jobDir, "worker.err")
		unrelated := filepath.Join(jobDir, "prompt.txt")
		for p, body := range map[string]string{
			f1:        "2026-12-08T10:01:00Z agy-run1 line\n",
			f2:        "2026-12-08T10:02:00Z worker stdout\n",
			f3:        "2026-12-08T10:03:00Z worker stderr\n",
			unrelated: "DO NOT MATCH PROMPT\n",
		} {
			if err := os.WriteFile(p, []byte(body), 0o644); err != nil {
				t.Fatal(err)
			}
		}
		now := time.Now()
		_ = os.Chtimes(f1, now.Add(-3*time.Minute), now.Add(-3*time.Minute))
		_ = os.Chtimes(f2, now.Add(-2*time.Minute), now.Add(-2*time.Minute))
		_ = os.Chtimes(f3, now.Add(-1*time.Minute), now.Add(-1*time.Minute))
		_ = os.Chtimes(unrelated, now.Add(time.Hour), now.Add(time.Hour))

		spec, ok := ResolveApp("agy-jobs")
		if !ok {
			t.Fatal("agy-jobs not registered")
		}
		cands := DiscoverLogs(env, spec, false)
		if len(cands) != 3 {
			t.Fatalf("agy-jobs(%s) expected 3 log files, got %d: %+v", goos, len(cands), cands)
		}
		if cands[0].path != f3 {
			t.Fatalf("agy-jobs(%s) expected newest %q, got %q", goos, f3, cands[0].path)
		}
		if ProviderForApp("agy-jobs") != "google" {
			t.Fatalf("expected ProviderForApp(agy-jobs)=google, got %q", ProviderForApp("agy-jobs"))
		}
	}
}

func TestBuildRemoteDialtoneCommandAndQuoting(t *testing.T) {
	unixCmd := BuildRemoteDialtoneCommand("linux", []string{"logs", "query", "--grep", "rate limit", "--regex", "err'or|warn"})
	if !strings.Contains(unixCmd, `if [ -x "$HOME/.dialtone/bin/dialtone" ]`) ||
		!strings.Contains(unixCmd, `else dialtone logs query`) ||
		!strings.Contains(unixCmd, `'rate limit'`) ||
		!strings.Contains(unixCmd, `'err'\''or|warn'`) {
		t.Fatalf("unexpected unix remote command:\n%s", unixCmd)
	}

	winCmd := BuildRemoteDialtoneCommand("windows", []string{"logs", "query", "--grep", "rate limit", "--regex", "err'or|warn"})
	if !strings.Contains(winCmd, `Test-Path "$env:USERPROFILE\.dialtone\bin\dialtone.exe"`) ||
		!strings.Contains(winCmd, `& "$env:USERPROFILE\.dialtone\bin\dialtone.exe" logs query`) ||
		!strings.Contains(winCmd, `else { dialtone logs query`) ||
		!strings.Contains(winCmd, `'rate limit'`) ||
		!strings.Contains(winCmd, `'err''or|warn'`) {
		t.Fatalf("unexpected windows remote command:\n%s", winCmd)
	}

	// Verify runRemoteNode picks Windows fallback when PeerOS specifies windows.
	var captured []string
	opts := Options{
		App:    "agy",
		Lines:  10,
		Node:   "node-c",
		PeerOS: map[string]string{"node-c": "windows"},
		ExecRunner: func(_ context.Context, _ string, args []string, stdout, _ io.Writer) error {
			captured = append([]string{}, args...)
			_, _ = fmt.Fprintln(stdout, "win-ok")
			return nil
		},
	}
	var out, errBuf bytes.Buffer
	if code := Run(context.Background(), DefaultEnv(), opts, &out, &errBuf); code != 0 {
		t.Fatalf("runRemoteNode windows exit=%d stderr=%s", code, errBuf.String())
	}
	joined := strings.Join(captured, " ")
	if !strings.Contains(joined, `$env:USERPROFILE\.dialtone\bin\dialtone.exe`) || !strings.Contains(joined, "logs agy -n 10") {
		t.Fatalf("expected Windows full-exe fallback in exec args, got: %q", joined)
	}
}

func TestQueryModesAndCombinations(t *testing.T) {
	home := t.TempDir()
	localAppData := filepath.Join(home, "AppData", "Local")
	env := Env{GOOS: "windows", HomeDir: home, LocalAppData: localAppData, AppData: filepath.Join(home, "AppData", "Roaming")}
	indexDir := filepath.Join(home, ".dialtone", "logs-index")
	now := time.Date(2026, 12, 8, 12, 0, 0, 0, time.UTC)

	// Create live agy log
	agyDir := filepath.Join(home, ".gemini", "antigravity-cli", "log")
	if err := os.MkdirAll(agyDir, 0o755); err != nil {
		t.Fatal(err)
	}
	agyLog := filepath.Join(agyDir, "cli.log")
	agyLines := []string{
		"2026-12-08T09:30:00Z INFO model=gemini-4-neon-high early startup",
		"2026-12-08T10:15:00Z WARN Request TIMEOUT status=504 Bearer sk-secret-must-not-match-1234567890",
		"2026-12-08T11:30:00Z ERROR another timeout status=502",
		"2026-12-08T11:55:00Z INFO completed cleanly",
	}
	if err := os.WriteFile(agyLog, []byte(strings.Join(agyLines, "\n")+"\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	// Create live codex-cli log
	codexDir := filepath.Join(home, ".codex", "log")
	if err := os.MkdirAll(codexDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(codexDir, "codex.log"), []byte(
		"2026-12-08T10:20:00Z WARN codex timeout status=503\n",
	), 0o644); err != nil {
		t.Fatal(err)
	}

	// Create live dialtone-agent runs: flat <UTC>-<cli>-<runid>.log and legacy logs/<id>/combined.log
	agentRunDir := filepath.Join(localAppData, "dialtone-agent", "logs")
	if err := os.MkdirAll(agentRunDir, 0o755); err != nil {
		t.Fatal(err)
	}
	flatRunPath := filepath.Join(agentRunDir, "20261208T103000Z-agy-runabc123.log")
	if err := os.WriteFile(flatRunPath, []byte(
		"2026-12-08T10:30:05Z INFO starting runabc123\n2026-12-08T10:31:00Z ERROR build FAILED in step 2\n",
	), 0o644); err != nil {
		t.Fatal(err)
	}
	legacyRunDir := filepath.Join(home, ".dialtone", "plugins", "agent", "logs", "t-leg456")
	if err := os.MkdirAll(legacyRunDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(legacyRunDir, "combined.log"), []byte(
		"2026-12-08T10:40:00Z INFO legacy run t-leg456 output\n",
	), 0o644); err != nil {
		t.Fatal(err)
	}

	// Seed index records across multiple hosts, apps, times, and a tagged run_id
	store := NewIndexStore(indexDir)
	if _, _, _, err := store.Merge(
		ChunkRecord{
			Host:           "node-a",
			App:            "agy",
			Provider:       "google",
			Model:          "gemini-4-neon-high",
			FirstTimestamp: "2026-12-08T09:00:00Z",
			LastTimestamp:  "2026-12-08T09:30:00Z",
			LineCount:      10,
			ByteSize:       200,
			SHA256:         strings.Repeat("1", 64),
			BlobTicket:     "iroh-blobs://ticket/t1",
			CapturedAt:     "2026-12-08T09:31:00Z",
		},
		ChunkRecord{
			Host:           "node-b",
			App:            "claude-code",
			Provider:       "anthropic",
			Model:          "claude-opus-4-6",
			FirstTimestamp: "2026-12-08T10:00:00Z",
			LastTimestamp:  "2026-12-08T10:45:00Z",
			LineCount:      20,
			ByteSize:       400,
			SHA256:         strings.Repeat("2", 64),
			BlobTicket:     "iroh-blobs://ticket/t2",
			CapturedAt:     "2026-12-08T10:46:00Z",
		},
		ChunkRecord{
			Host:           "node-a",
			App:            "dialtone-agent",
			Provider:       "dialtone",
			Model:          "unknown",
			FirstTimestamp: "2026-12-08T11:00:00Z",
			LastTimestamp:  "2026-12-08T11:10:00Z",
			LineCount:      5,
			ByteSize:       100,
			SHA256:         strings.Repeat("3", 64),
			BlobTicket:     "iroh-blobs://ticket/t3",
			CapturedAt:     "2026-12-08T11:11:00Z",
			RunID:          "idxrun789",
		},
	); err != nil {
		t.Fatal(err)
	}

	runQ := func(args ...string) (int, string, string) {
		t.Helper()
		full := append([]string{"query", "--index-dir", indexDir}, args...)
		opts, err := ParseArgs(full)
		if err != nil {
			t.Fatalf("ParseArgs(%v): %v", full, err)
		}
		opts.HostName = "node-a"
		opts.NowFunc = func() time.Time { return now }
		var out, errBuf bytes.Buffer
		code := Run(context.Background(), env, opts, &out, &errBuf)
		return code, out.String(), errBuf.String()
	}

	// 1. Time range --since + --until with short "2026-12-08T10:00" and duration "1h"
	code, outStr, errStr := runQ("--since", "2026-12-08T10:00", "--until", "1h", "--json")
	if code != 0 {
		t.Fatalf("since+until query failed: %d %s", code, errStr)
	}
	var recs []ChunkRecord
	if err := json.Unmarshal([]byte(outStr), &recs); err != nil {
		t.Fatalf("decode json: %v\n%s", err, outStr)
	}
	// Window [10:00, 11:00] -> matches only node-b claude-code (10:45Z)
	if len(recs) != 1 || recs[0].Host != "node-b" || recs[0].App != "claude-code" {
		t.Fatalf("expected only node-b claude-code in [10:00, 11:00], got: %+v", recs)
	}

	// Invalid range (--until before --since) returns exit 2
	code, _, _ = runQ("--since", "30m", "--until", "2h")
	if code != 2 {
		t.Fatalf("expected exit 2 when --until < --since, got %d", code)
	}

	// 2. --grep + -i + --app + --since + --until (AND semantics + redaction before match)
	code, outStr, errStr = runQ("--app", "agy", "--grep", "timeout", "-i", "--since", "2026-12-08T10:00", "--until", "2026-12-08T11:00", "--json")
	if code != 0 {
		t.Fatalf("grep query failed: %d %s", code, errStr)
	}
	var lines []LogLineMatch
	if err := json.Unmarshal([]byte(outStr), &lines); err != nil {
		t.Fatalf("decode line json: %v\n%s", err, outStr)
	}
	if len(lines) != 1 || lines[0].Node != "node-a" || lines[0].App != "agy" || lines[0].File != "cli.log" || lines[0].Timestamp != "2026-12-08T10:15:00Z" {
		t.Fatalf("unexpected grep+time matches: %+v", lines)
	}
	if strings.Contains(lines[0].Text, "sk-secret-must-not-match-1234567890") || !strings.Contains(lines[0].Text, "[redacted]") {
		t.Fatalf("grep output failed to redact secret: %+v", lines[0])
	}

	// Secret values must NOT be matchable via --grep (redaction happens before match)
	code, outStr, _ = runQ("--grep", "sk-secret-must-not-match", "--json")
	if code != 0 {
		t.Fatalf("secret grep query exit=%d", code)
	}
	var secretMatches []LogLineMatch
	_ = json.Unmarshal([]byte(outStr), &secretMatches)
	if len(secretMatches) != 0 {
		t.Fatalf("redacted secret must never match --grep, got: %+v", secretMatches)
	}

	// 3. --regex + --host + --limit + --desc
	code, outStr, errStr = runQ("--host", "node-a", "--regex", `status=50[234]`, "--desc", "--limit", "2", "--json")
	if code != 0 {
		t.Fatalf("regex query failed: %d %s", code, errStr)
	}
	var reMatches []LogLineMatch
	if err := json.Unmarshal([]byte(outStr), &reMatches); err != nil {
		t.Fatalf("decode regex json: %v\n%s", err, outStr)
	}
	// Matching lines: 10:15 (agy 504), 10:20 (codex 503), 11:30 (agy 502). Desc limit 2 -> 11:30 then 10:20.
	if len(reMatches) != 2 || reMatches[0].Timestamp != "2026-12-08T11:30:00Z" || reMatches[1].App != "codex-cli" {
		t.Fatalf("unexpected regex desc limit matches: %+v", reMatches)
	}

	// Invalid regex -> exit 2
	code, _, _ = runQ("--regex", "[unclosed")
	if code != 2 {
		t.Fatalf("expected exit 2 for invalid regex, got %d", code)
	}

	// 4. --run <run-id>: flat file, legacy combined.log, and indexed record
	for _, tc := range []struct {
		runID     string
		wantSrc   string
		wantCount int
	}{
		{"runabc123", "live", 1},
		{"t-leg456", "live", 1},
		{"idxrun789", "", 1},
	} {
		code, outStr, errStr = runQ("--run", tc.runID, "--json")
		if code != 0 {
			t.Fatalf("--run %s failed: %d %s", tc.runID, code, errStr)
		}
		var runRecs []ChunkRecord
		if err := json.Unmarshal([]byte(outStr), &runRecs); err != nil {
			t.Fatalf("decode --run %s json: %v\n%s", tc.runID, err, outStr)
		}
		if len(runRecs) != tc.wantCount || !strings.EqualFold(runRecs[0].RunID, tc.runID) {
			t.Fatalf("--run %s unexpected recs: %+v", tc.runID, runRecs)
		}
	}

	// 5. Combined --run + --grep -i
	code, outStr, errStr = runQ("--run", "runabc123", "--grep", "failed", "-i", "--json")
	if code != 0 {
		t.Fatalf("--run + --grep failed: %d %s", code, errStr)
	}
	var runLines []LogLineMatch
	if err := json.Unmarshal([]byte(outStr), &runLines); err != nil {
		t.Fatalf("decode run+grep json: %v\n%s", err, outStr)
	}
	if len(runLines) != 1 || runLines[0].RunID != "runabc123" || !strings.Contains(runLines[0].Text, "FAILED") {
		t.Fatalf("unexpected --run + --grep matches: %+v", runLines)
	}

	// 6. --node remote forwarding uses full-exe-path fallback
	var capturedExec []string
	remoteOpts, err := ParseArgs([]string{"query", "--node", "node-c", "--app", "agy", "--grep", "timeout", "-i", "--since", "2h", "--until", "30m", "--json"})
	if err != nil {
		t.Fatal(err)
	}
	remoteOpts.HostName = "node-a"
	remoteOpts.PeerOS = map[string]string{"node-c": "windows"}
	remoteOpts.ExecRunner = func(_ context.Context, _ string, args []string, stdout, _ io.Writer) error {
		capturedExec = append([]string{}, args...)
		_, _ = fmt.Fprintln(stdout, "[]")
		return nil
	}
	var rOut, rErr bytes.Buffer
	if code := Run(context.Background(), env, remoteOpts, &rOut, &rErr); code != 0 {
		t.Fatalf("remote query failed: %d %s", code, rErr.String())
	}
	joinedExec := strings.Join(capturedExec, " ")
	for _, want := range []string{
		"exec --node node-c -- ",
		`$env:USERPROFILE\.dialtone\bin\dialtone.exe`,
		"logs query --host node-c --app agy --since 2h --until 30m --grep timeout -i --json",
	} {
		if !strings.Contains(joinedExec, want) {
			t.Fatalf("remote query exec args missing %q:\n%s", want, joinedExec)
		}
	}
}

func TestLogsAgentDefaultWindowSinceLabelingUnreachableAndJSON(t *testing.T) {
	home := t.TempDir()
	localAppData := filepath.Join(home, "AppData", "Local")
	env := Env{GOOS: "windows", HomeDir: home, LocalAppData: localAppData, AppData: filepath.Join(home, "AppData", "Roaming")}
	now := time.Date(2026, 12, 8, 12, 0, 0, 0, time.UTC)

	// Local agy log: one line inside 30s, one line inside 5m, one old line
	agyDir := filepath.Join(home, ".gemini", "antigravity-cli", "log")
	_ = os.MkdirAll(agyDir, 0o755)
	agyLog := filepath.Join(agyDir, "cli.log")
	_ = os.WriteFile(agyLog, []byte(strings.Join([]string{
		"2026-12-08T11:50:00Z old line outside 5m",
		"2026-12-08T11:57:00Z mid line inside 5m",
		"2026-12-08T11:59:45Z fresh agy line token=tok_secret_local_123456789",
	}, "\n")+"\n"), 0o644)
	_ = os.Chtimes(agyLog, now.Add(-15*time.Second), now.Add(-15*time.Second))

	// Local agy-jobs log with NO timestamp in line -> falls back to file mtime
	jobDir := filepath.Join(home, "agy-jobs", "gb131-demo")
	_ = os.MkdirAll(jobDir, 0o755)
	jobOut := filepath.Join(jobDir, "agy.out")
	_ = os.WriteFile(jobOut, []byte("untimestamped agy job progress line\n"), 0o644)
	_ = os.Chtimes(jobOut, now.Add(-10*time.Second), now.Add(-10*time.Second))

	// Local dialtone-agent run file
	agentDir := filepath.Join(localAppData, "dialtone-agent", "logs")
	_ = os.MkdirAll(agentDir, 0o755)
	agentRun := filepath.Join(agentDir, "20261208T115950Z-agy-abc12345.log")
	_ = os.WriteFile(agentRun, []byte("2026-12-08T11:59:52Z agent run step complete\n"), 0o644)
	_ = os.Chtimes(agentRun, now.Add(-8*time.Second), now.Add(-8*time.Second))

	// Non-agent app (dialtone-node) must NOT appear in default `logs agent`
	dtDir := filepath.Join(home, ".dialtone")
	_ = os.MkdirAll(dtDir, 0o755)
	daemonLog := filepath.Join(dtDir, "daemon.log")
	_ = os.WriteFile(daemonLog, []byte("2026-12-08T11:59:55Z non-agent daemon beat\n"), 0o644)
	_ = os.Chtimes(daemonLog, now.Add(-5*time.Second), now.Add(-5*time.Second))

	// Fake mesh discovery: node-a (local), node-b (macos, ok), node-c (windows, unreachable), vm-us (linux, old plugin)
	discover := func(_ context.Context, _ Env, _ Options) ([]MeshNode, string, error) {
		return []MeshNode{
			{Name: "node-a", OS: "windows", Local: true},
			{Name: "node-b", OS: "macos", Local: false},
			{Name: "node-c", OS: "windows", Local: false},
			{Name: "vm-us", OS: "linux", Local: false},
		}, "node-a", nil
	}

	var mu sync.Mutex
	seenExecByNode := map[string]string{}

	fakeExec := func(_ context.Context, _ string, args []string, stdout, stderr io.Writer) error {
		joined := strings.Join(args, " ")
		nodeName := ""
		for i := 0; i < len(args)-1; i++ {
			if args[i] == "--node" {
				nodeName = args[i+1]
				break
			}
		}
		mu.Lock()
		seenExecByNode[nodeName] = joined
		mu.Unlock()

		switch nodeName {
		case "node-b":
			rep := AgentReport{
				Since: "30s",
				Nodes: []AgentNodeStatus{{Node: "node-b", Local: true, OS: "macos", Status: "ok", Lines: 1}},
				Lines: []LogLineMatch{
					{
						Node:       "node-b",
						App:        "claude-code",
						File:       "session.jsonl",
						Timestamp:  "2026-12-08T11:59:50Z",
						TimeSource: "parsed",
						Text:       "remote claude ok Authorization: Bearer remote_secret_token_987654321",
					},
				},
			}
			return json.NewEncoder(stdout).Encode(rep)
		case "node-c":
			_, _ = fmt.Fprintln(stderr, "502: connect to node-c timed out")
			return fmt.Errorf("exit status 1")
		case "vm-us":
			_, _ = fmt.Fprintln(stderr, `dialtone logs: unknown app "agent"`)
			return fmt.Errorf("exit status 2")
		default:
			return fmt.Errorf("unexpected node %q", nodeName)
		}
	}

	// 1. Default 30s text output (finite snapshot via --no-follow)
	opts, err := ParseArgs([]string{"agent", "--no-follow"})
	if err != nil {
		t.Fatal(err)
	}
	opts.HostName = "node-a"
	opts.NowFunc = func() time.Time { return now }
	opts.DiscoverNodes = discover
	opts.ExecRunner = fakeExec

	var out, errBuf bytes.Buffer
	if code := Run(context.Background(), env, opts, &out, &errBuf); code != 0 {
		t.Fatalf("logs agent exited %d stderr=%s", code, errBuf.String())
	}
	text := out.String()
	// Check labeling, content, redaction, and exclusions
	for _, want := range []string{
		"[node-a/agy] 2026-12-08T11:59:45Z fresh agy line",
		"[node-a/agy-jobs] 2026-12-08T11:59:50Z untimestamped agy job progress line",
		"[node-b/claude-code] 2026-12-08T11:59:50Z remote claude ok",
		"[node-a/dialtone-agent] 2026-12-08T11:59:52Z agent run step complete",
		"Nodes reached (2): node-a, node-b",
		"Nodes unreachable (2): node-c (timed out), vm-us (remote logs plugin needs upgrade (missing 'agent' subcommand))",
	} {
		if !strings.Contains(text, want) {
			t.Fatalf("agent output missing %q:\n%s", want, text)
		}
	}
	for _, forbidden := range []string{
		"mid line inside 5m",
		"old line outside 5m",
		"non-agent daemon beat",
		"tok_secret_local_123456789",
		"remote_secret_token_987654321",
	} {
		if strings.Contains(text, forbidden) {
			t.Fatalf("agent output must not contain %q:\n%s", forbidden, text)
		}
	}

	// Verify OS-appropriate full-exe-path fallback commands were constructed for each remote node.
	if !strings.Contains(seenExecByNode["node-c"], `$env:USERPROFILE\.dialtone\bin\dialtone.exe`) {
		t.Fatalf("expected Windows full-exe fallback for node-c, got: %s", seenExecByNode["node-c"])
	}
	if !strings.Contains(seenExecByNode["node-b"], `$HOME/.dialtone/bin/dialtone`) {
		t.Fatalf("expected Unix full-exe fallback for node-b, got: %s", seenExecByNode["node-b"])
	}

	// 2. --since 5m --json shape check
	jsonOpts, err := ParseArgs([]string{"agent", "--since", "5m", "--json"})
	if err != nil {
		t.Fatal(err)
	}
	jsonOpts.HostName = "node-a"
	jsonOpts.NowFunc = func() time.Time { return now }
	jsonOpts.DiscoverNodes = discover
	jsonOpts.ExecRunner = fakeExec

	out.Reset()
	errBuf.Reset()
	if code := Run(context.Background(), env, jsonOpts, &out, &errBuf); code != 0 {
		t.Fatalf("logs agent --since 5m --json exited %d stderr=%s", code, errBuf.String())
	}
	var rep AgentReport
	if err := json.Unmarshal(out.Bytes(), &rep); err != nil {
		t.Fatalf("unmarshal agent JSON: %v\n%s", err, out.String())
	}
	if rep.Since != "5m" || rep.Cutoff != "2026-12-08T11:55:00Z" || rep.LineTimeRule == "" {
		t.Fatalf("unexpected report header: %+v", rep)
	}
	if len(rep.Nodes) != 4 {
		t.Fatalf("expected 4 node statuses in JSON, got %d: %+v", len(rep.Nodes), rep.Nodes)
	}
	statusByNode := map[string]AgentNodeStatus{}
	for _, n := range rep.Nodes {
		statusByNode[n.Node] = n
	}
	if statusByNode["node-a"].Status != "ok" || !statusByNode["node-a"].Local ||
		statusByNode["node-b"].Status != "ok" ||
		statusByNode["node-c"].Status != "unreachable" ||
		statusByNode["vm-us"].Status != "unreachable" {
		t.Fatalf("unexpected node statuses: %+v", statusByNode)
	}

	// Verify 5m window includes "mid line inside 5m" and mtime fallback has time_source="mtime"
	foundMid := false
	foundMtime := false
	for _, l := range rep.Lines {
		if strings.Contains(l.Text, "mid line inside 5m") && l.TimeSource == "parsed" {
			foundMid = true
		}
		if l.App == "agy-jobs" && l.TimeSource == "mtime" {
			foundMtime = true
		}
	}
	if !foundMid || !foundMtime {
		t.Fatalf("expected foundMid=%v foundMtime=%v in lines: %+v", foundMid, foundMtime, rep.Lines)
	}

	// 3. Explicit --node (repeatable + comma), --app, --grep, -n per-source cap
	capOpts, err := ParseArgs([]string{"agent", "--since", "5m", "--node", "node-a", "--app", "agy", "-n", "1", "--json"})
	if err != nil {
		t.Fatal(err)
	}
	capOpts.HostName = "node-a"
	capOpts.NowFunc = func() time.Time { return now }
	capOpts.DiscoverNodes = discover
	capOpts.ExecRunner = fakeExec

	out.Reset()
	errBuf.Reset()
	if code := Run(context.Background(), env, capOpts, &out, &errBuf); code != 0 {
		t.Fatalf("capped agent exited %d stderr=%s", code, errBuf.String())
	}
	var capRep AgentReport
	if err := json.Unmarshal(out.Bytes(), &capRep); err != nil {
		t.Fatal(err)
	}
	if len(capRep.Nodes) != 1 || capRep.Nodes[0].Node != "node-a" {
		t.Fatalf("expected only node-a node, got: %+v", capRep.Nodes)
	}
	if len(capRep.Lines) != 1 || !strings.Contains(capRep.Lines[0].Text, "fresh agy line") {
		t.Fatalf("expected -n 1 to keep newest agy line only, got: %+v", capRep.Lines)
	}
}

func TestHelpTextsHaveNoEmDashesAndDocumentNewSyntax(t *testing.T) {
	checks := []struct {
		args []string
		want []string
	}{
		{
			args: []string{"--help"},
			want: []string{"dialtone logs agent", "dialtone logs query", "--until", "--grep", "--regex", "--run", "agy-jobs"},
		},
		{
			args: []string{"query", "--help"},
			want: []string{"--node", "--host", "--app", "--since", "--until", "--grep", "--regex", "-i", "--run", "2026-12-08T10:00"},
		},
		{
			args: []string{"agent", "--help"},
			want: []string{"--since", "--node", "--app", "--grep", "-n", "--json", "30s", "agy-jobs", "dialtone-agent", "file mtime"},
		},
	}

	for _, tc := range checks {
		opts, err := ParseArgs(tc.args)
		if err != nil {
			t.Fatalf("ParseArgs(%v): %v", tc.args, err)
		}
		var out, errBuf bytes.Buffer
		if code := Run(context.Background(), DefaultEnv(), opts, &out, &errBuf); code != 0 {
			t.Fatalf("help(%v) exit=%d stderr=%s", tc.args, code, errBuf.String())
		}
		text := out.String()
		if strings.Contains(text, "\u2014") {
			t.Fatalf("help(%v) must not contain em-dash characters", tc.args)
		}
		for _, w := range tc.want {
			if !strings.Contains(text, w) {
				t.Fatalf("help(%v) missing %q:\n%s", tc.args, w, text)
			}
		}
	}
}

func TestGlogPrefixTimestampPrecedenceAndUTF16LELogs(t *testing.T) {
	// Glog entry from 11:23:59 containing a future expiry timestamp 12:10:20 must parse as 11:23:59.
	ref := time.Date(2026, 12, 8, 12, 0, 0, 0, time.Local)
	line := "I1208 11:23:59.130817 466 keyring.go:1] token, expiry=2026-12-08 12:10:20.9537881 -0800 PST expired=false"
	ts, ok := ParseTimestampFromLine(line, ref)
	if !ok {
		t.Fatalf("expected timestamp to parse from glog line")
	}
	wantLocal := time.Date(2026, 12, 8, 11, 23, 59, 130817000, time.Local).UTC()
	if !ts.Equal(wantLocal) {
		t.Fatalf("ParseTimestampFromLine = %s, want %s (glog prefix must beat body expiry)", ts.Format(time.RFC3339Nano), wantLocal.Format(time.RFC3339Nano))
	}

	// UTF-16LE file (as written by Windows PowerShell redirection) should decode cleanly in TailLines and QueryLines.
	home := t.TempDir()
	jobDir := filepath.Join(home, "agy-jobs", "utf16-job")
	if err := os.MkdirAll(jobDir, 0o755); err != nil {
		t.Fatal(err)
	}
	outPath := filepath.Join(jobDir, "agy-test.out")
	msg := "2026-12-08T11:59:00Z UTF16 job line ok\r\n"
	utf16Bytes := []byte{0xff, 0xfe}
	for _, r := range msg {
		utf16Bytes = append(utf16Bytes, byte(r), 0x00)
	}
	if err := os.WriteFile(outPath, utf16Bytes, 0o644); err != nil {
		t.Fatal(err)
	}
	lines, err := TailLines(outPath, 10)
	if err != nil {
		t.Fatal(err)
	}
	if len(lines) != 1 || lines[0] != "2026-12-08T11:59:00Z UTF16 job line ok" {
		t.Fatalf("unexpected decoded UTF-16LE lines: %#v", lines)
	}

	// summarizeRemoteAgentError recognizes older logs plugin rejecting --local.
	reason := summarizeRemoteAgentError(context.Background(), fmt.Errorf("exit status 2"), "", `dialtone logs: unknown flag "--local"`)
	if !strings.Contains(reason, "needs upgrade") {
		t.Fatalf("expected upgrade hint for unknown flag --local, got: %q", reason)
	}
}
