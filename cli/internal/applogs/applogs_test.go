package applogs

import (
	"bytes"
	"context"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func TestAppRegistryHasSeparateMacOSAndWindowsEntries(t *testing.T) {
	requiredApps := []string{
		"claude",
		"antigravity",
		"chatgpt",
		"grok-bot",
		"claude-code",
		"codex-cli",
		"agy",
		"gemini-cli",
		"dialtone-agent",
		"dialtone-task",
		"dialtone-node",
		"adb",
		"sim-serve",
		"metaquest-robot",
	}
	for _, name := range requiredApps {
		spec, ok := ResolveApp(name)
		if !ok {
			t.Fatalf("expected app %q to be registered", name)
		}
		if len(spec.DarwinPaths) == 0 {
			t.Fatalf("app %q missing macOS path entries", name)
		}
		if len(spec.WindowsPaths) == 0 {
			t.Fatalf("app %q missing Windows path entries", name)
		}
	}

	// Verify aliases
	if spec, ok := ResolveApp("codex"); !ok || spec.Name != "chatgpt" {
		t.Fatalf("expected alias codex -> chatgpt, got ok=%v spec=%+v", ok, spec)
	}
	if spec, ok := ResolveApp("antigravity-cli"); !ok || spec.Name != "agy" {
		t.Fatalf("expected alias antigravity-cli -> agy, got ok=%v spec=%+v", ok, spec)
	}
	if spec, ok := ResolveApp("logcat"); !ok || spec.Name != "adb" {
		t.Fatalf("expected alias logcat -> adb, got ok=%v spec=%+v", ok, spec)
	}
}

func TestPathResolutionAndNewestFileSelection(t *testing.T) {
	root := t.TempDir()

	// macOS layout
	macHome := filepath.Join(root, "mac")
	claudeMacDir := filepath.Join(macHome, "Library", "Logs", "Claude")
	if err := os.MkdirAll(claudeMacDir, 0o755); err != nil {
		t.Fatal(err)
	}
	oldFile := filepath.Join(claudeMacDir, "old.log")
	newFile := filepath.Join(claudeMacDir, "main.log")
	if err := os.WriteFile(oldFile, []byte("old-line\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(newFile, []byte("new-line\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	now := time.Now()
	if err := os.Chtimes(oldFile, now.Add(-2*time.Hour), now.Add(-2*time.Hour)); err != nil {
		t.Fatal(err)
	}
	if err := os.Chtimes(newFile, now.Add(-1*time.Minute), now.Add(-1*time.Minute)); err != nil {
		t.Fatal(err)
	}

	// Also place a newer recursive chatgpt log on macOS
	codexDir := filepath.Join(macHome, "Library", "Logs", "com.openai.codex", "2026", "12", "06")
	if err := os.MkdirAll(codexDir, 0o755); err != nil {
		t.Fatal(err)
	}
	codexLog := filepath.Join(codexDir, "codex-desktop-123.log")
	if err := os.WriteFile(codexLog, []byte("codex-mac-line\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	macEnv := Env{GOOS: "darwin", HomeDir: macHome}
	claudeSpec, _ := ResolveApp("claude")
	got, err := FindNewestLog(macEnv, claudeSpec)
	if err != nil {
		t.Fatalf("FindNewestLog claude mac: %v", err)
	}
	if got != newFile {
		t.Fatalf("expected newest file %q, got %q", newFile, got)
	}

	chatgptSpec, _ := ResolveApp("chatgpt")
	gotCodex, err := FindNewestLog(macEnv, chatgptSpec)
	if err != nil {
		t.Fatalf("FindNewestLog chatgpt mac: %v", err)
	}
	if gotCodex != codexLog {
		t.Fatalf("expected newest recursive chatgpt log %q, got %q", codexLog, gotCodex)
	}

	// Windows layout with Packages glob
	winHome := filepath.Join(root, "win")
	winLocal := filepath.Join(winHome, "AppData", "Local")
	winRoam := filepath.Join(winHome, "AppData", "Roaming")
	winPkgLogs := filepath.Join(winLocal, "Packages", "Claude_abc123", "LocalCache", "Roaming", "Claude", "logs")
	if err := os.MkdirAll(winPkgLogs, 0o755); err != nil {
		t.Fatal(err)
	}
	pkgLog := filepath.Join(winPkgLogs, "main.log")
	if err := os.WriteFile(pkgLog, []byte("pkg-win-line\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	winEnv := Env{
		GOOS:         "windows",
		HomeDir:      winHome,
		LocalAppData: winLocal,
		AppData:      winRoam,
	}
	gotWin, err := FindNewestLog(winEnv, claudeSpec)
	if err != nil {
		t.Fatalf("FindNewestLog claude win: %v", err)
	}
	if gotWin != pkgLog {
		t.Fatalf("expected windows package log %q, got %q", pkgLog, gotWin)
	}
}

func TestTailLargeFileWithoutReadingWholeFile(t *testing.T) {
	dir := t.TempDir()
	bigPath := filepath.Join(dir, "huge.log")
	f, err := os.Create(bigPath)
	if err != nil {
		t.Fatal(err)
	}
	// Write ~3 MB of lines (30,000 lines * ~105 bytes)
	const totalLines = 30000
	pad := strings.Repeat("x", 90)
	for i := 1; i <= totalLines; i++ {
		if _, err := fmt.Fprintf(f, "line-%06d %s\n", i, pad); err != nil {
			t.Fatal(err)
		}
	}
	info, err := f.Stat()
	if err != nil {
		t.Fatal(err)
	}
	if err := f.Close(); err != nil {
		t.Fatal(err)
	}

	lines, bytesRead, err := tailLinesWithStats(bigPath, 15)
	if err != nil {
		t.Fatalf("tailLinesWithStats: %v", err)
	}
	if len(lines) != 15 {
		t.Fatalf("expected 15 lines, got %d", len(lines))
	}
	if !strings.HasPrefix(lines[0], "line-029986 ") {
		t.Fatalf("unexpected first tailed line: %q", lines[0])
	}
	if !strings.HasPrefix(lines[14], "line-030000 ") {
		t.Fatalf("unexpected last tailed line: %q", lines[14])
	}
	if bytesRead >= info.Size()/4 {
		t.Fatalf("expected to read only tail of file, read %d of %d bytes", bytesRead, info.Size())
	}
}

func TestRedactionAndNeverReadFiles(t *testing.T) {
	jwtSample := "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U"
	sample := strings.Join([]string{
		"connecting with api_key=sk-proj-1234567890abcdef1234567890abcdef",
		"Authorization: Bearer super_secret_bearer_token_987654321",
		"jwt token seen: " + jwtSample,
		"db_password=correcthorsebatterystaple user_token=tok_abcdef123456 credential=mycredvalue",
		"-----BEGIN RSA PRIVATE KEY-----",
		"MIIEowIBAAKCAQEAtestprivatekeybodyline1",
		"MIIEowIBAAKCAQEAtestprivatekeybodyline2",
		"-----END RSA PRIVATE KEY-----",
		"normal log line ok",
	}, "\n")

	redacted := RedactText(sample)
	for _, leaked := range []string{
		"sk-proj-1234567890abcdef1234567890abcdef",
		"super_secret_bearer_token_987654321",
		jwtSample,
		"correcthorsebatterystaple",
		"tok_abcdef123456",
		"mycredvalue",
		"MIIEowIBAAKCAQEAtestprivatekeybodyline1",
		"MIIEowIBAAKCAQEAtestprivatekeybodyline2",
	} {
		if strings.Contains(redacted, leaked) {
			t.Fatalf("secret leaked in redacted output: %q\nfull output:\n%s", leaked, redacted)
		}
	}
	if !strings.Contains(redacted, "[redacted]") {
		t.Fatalf("expected [redacted] marker in output:\n%s", redacted)
	}
	if !strings.Contains(redacted, "normal log line ok") {
		t.Fatalf("normal log line should be preserved:\n%s", redacted)
	}

	// Verify never-read filenames and folders are refused
	blockedPaths := []string{
		"/tmp/auth.log",
		"/tmp/api-token.log",
		"/tmp/mesh.key",
		"/tmp/credentials.txt",
		"/tmp/cookies.log",
		"/tmp/pairing.log",
		"/tmp/server.pem",
		"/tmp/ca.crt",
		"/tmp/history.sqlite",
		"/tmp/Local State",
		"/tmp/leveldb/00001.log",
		"/tmp/Cache/data.log",
		"/tmp/Partitions/app/debug.log",
		"/tmp/Local Storage/app.log",
		"/tmp/Keychains/app.log",
		"/tmp/sentry/event.log",
		"/Users/test/.codex/auth.json",
		"/tmp/notes.json",
	}
	for _, p := range blockedPaths {
		if IsPathSafe(p) {
			t.Fatalf("expected path %q to be refused by IsPathSafe", p)
		}
	}

	// Verify LocalCache on Windows UWP is NOT falsely blocked as Cache
	allowedUWP := filepath.Join("C:", "Users", "timca", "AppData", "Local", "Packages", "Claude_123", "LocalCache", "Roaming", "Claude", "logs", "main.log")
	if !IsPathSafe(allowedUWP) {
		t.Fatalf("expected UWP LocalCache path %q to be allowed", allowedUWP)
	}
}

func TestFileFlagSelectionAndRejection(t *testing.T) {
	home := t.TempDir()
	claudeDir := filepath.Join(home, "Library", "Logs", "Claude")
	if err := os.MkdirAll(claudeDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(claudeDir, "main.log"), []byte("from-main\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(claudeDir, "ssh.log"), []byte("from-ssh\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(claudeDir, "auth.log"), []byte("secret-auth\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	env := Env{GOOS: "darwin", HomeDir: home}

	// Valid --file selection
	var out, errBuf bytes.Buffer
	code := Run(context.Background(), env, Options{App: "claude", File: "ssh.log", Lines: 10}, &out, &errBuf)
	if code != 0 || !strings.Contains(out.String(), "from-ssh") {
		t.Fatalf("expected ssh.log content, code=%d out=%q err=%q", code, out.String(), errBuf.String())
	}

	// Reject path separators and traversal
	for _, bad := range []string{"../main.log", "sub/ssh.log", `sub\ssh.log`, "auth.log", "token.txt", "mesh.key"} {
		out.Reset()
		errBuf.Reset()
		code := Run(context.Background(), env, Options{App: "claude", File: bad, Lines: 10}, &out, &errBuf)
		if code == 0 {
			t.Fatalf("expected --file %q to be rejected, got code 0 out=%q", bad, out.String())
		}
	}

	// dialtone-agent --file <task-id> selects logs/<task-id>/combined.log
	taskDir := filepath.Join(home, ".dialtone", "plugins", "agent", "logs", "t-abc123")
	if err := os.MkdirAll(taskDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(taskDir, "combined.log"), []byte("agent-task-line\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	out.Reset()
	errBuf.Reset()
	code = Run(context.Background(), env, Options{App: "dialtone-agent", File: "t-abc123", Lines: 10}, &out, &errBuf)
	if code != 0 || !strings.Contains(out.String(), "agent-task-line") {
		t.Fatalf("expected dialtone-agent task-id log, code=%d out=%q err=%q", code, out.String(), errBuf.String())
	}

	// dialtone-agent --file <in-progress-task-id> falls back to stdout.log when combined.log is not written yet
	liveTaskDir := filepath.Join(home, ".dialtone", "plugins", "agent", "logs", "t-live999")
	if err := os.MkdirAll(liveTaskDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(liveTaskDir, "stdout.log"), []byte("live-stdout-line\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	out.Reset()
	errBuf.Reset()
	code = Run(context.Background(), env, Options{App: "dialtone-agent", File: "t-live999", Lines: 10}, &out, &errBuf)
	if code != 0 || !strings.Contains(out.String(), "live-stdout-line") {
		t.Fatalf("expected dialtone-agent live stdout fallback, code=%d out=%q err=%q", code, out.String(), errBuf.String())
	}
}

func TestNotInstalledAndUnknownAppMessages(t *testing.T) {
	home := t.TempDir()
	env := Env{GOOS: "windows", HomeDir: home, LocalAppData: filepath.Join(home, "Local"), AppData: filepath.Join(home, "Roaming")}

	var out, errBuf bytes.Buffer
	code := Run(context.Background(), env, Options{App: "chatgpt", Lines: 20}, &out, &errBuf)
	if code != 0 {
		t.Fatalf("expected exit 0 for not-installed chatgpt, got %d stderr=%q", code, errBuf.String())
	}
	if !strings.Contains(strings.ToLower(out.String()), "chatgpt") || !strings.Contains(strings.ToLower(out.String()), "not installed") {
		t.Fatalf("expected clear not-installed message, got %q", out.String())
	}

	// Unknown app exits non-zero and prints valid app names
	out.Reset()
	errBuf.Reset()
	code = Run(context.Background(), env, Options{App: "nonexistent-app", Lines: 20}, &out, &errBuf)
	if code == 0 {
		t.Fatalf("expected non-zero exit for unknown app")
	}
	combined := out.String() + errBuf.String()
	for _, valid := range []string{"claude", "claude-code", "antigravity", "chatgpt", "dialtone-agent", "adb", "sim-serve", "metaquest-robot", "logcat -> adb"} {
		if !strings.Contains(combined, valid) {
			t.Fatalf("expected valid app name %q in unknown-app output: %q", valid, combined)
		}
	}
}

func TestClaudeCodeCompactJSONLSummaryAndSkipSubagents(t *testing.T) {
	home := t.TempDir()
	projDir := filepath.Join(home, ".claude", "projects", "demo-proj")
	subDir := filepath.Join(projDir, "subagents")
	if err := os.MkdirAll(subDir, 0o755); err != nil {
		t.Fatal(err)
	}
	mainSession := filepath.Join(projDir, "session1.jsonl")
	subSession := filepath.Join(subDir, "sub1.jsonl")

	longText := strings.Repeat("hello world ", 40)
	var lines []string
	for i := 1; i <= 25; i++ {
		lines = append(lines, fmt.Sprintf(`{"timestamp":"2026-12-06T20:00:%02dZ","type":"assistant","message":{"content":[{"type":"text","text":"msg %d %s"}]}}`, i, i, longText))
	}
	if err := os.WriteFile(mainSession, []byte(strings.Join(lines, "\n")+"\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(subSession, []byte(`{"timestamp":"2026-12-06T21:00:00Z","type":"user","message":{"content":"from-subagent"}}`+"\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	// Make subagent file newer to verify it is skipped by default
	now := time.Now()
	_ = os.Chtimes(mainSession, now.Add(-5*time.Minute), now.Add(-5*time.Minute))
	_ = os.Chtimes(subSession, now, now)

	env := Env{GOOS: "darwin", HomeDir: home}
	var out, errBuf bytes.Buffer
	code := Run(context.Background(), env, Options{App: "claude-code", Lines: 20}, &out, &errBuf)
	if code != 0 {
		t.Fatalf("claude-code failed code=%d stderr=%q", code, errBuf.String())
	}
	gotLines := strings.Split(strings.TrimSpace(out.String()), "\n")
	if len(gotLines) != 20 {
		t.Fatalf("expected 20 compact lines, got %d:\n%s", len(gotLines), out.String())
	}
	for idx, l := range gotLines {
		if strings.Contains(l, `"message"`) || strings.Contains(l, `{"timestamp"`) {
			t.Fatalf("line %d dumped raw JSON: %q", idx, l)
		}
		if len(l) > 250 {
			t.Fatalf("line %d exceeds 250 chars (%d): %q", idx, len(l), l)
		}
		if strings.Contains(l, "from-subagent") {
			t.Fatalf("subagent transcript should be skipped unless --file is given")
		}
	}
}

func TestFollowStreamsAppendedLinesWithTimeout(t *testing.T) {
	home := t.TempDir()
	claudeDir := filepath.Join(home, "Library", "Logs", "Claude")
	if err := os.MkdirAll(claudeDir, 0o755); err != nil {
		t.Fatal(err)
	}
	logPath := filepath.Join(claudeDir, "main.log")
	if err := os.WriteFile(logPath, []byte("initial-1\ninitial-2\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	env := Env{GOOS: "darwin", HomeDir: home}
	var out, errBuf bytes.Buffer

	done := make(chan int, 1)
	go func() {
		code := Run(context.Background(), env, Options{
			App:     "claude",
			Lines:   5,
			Follow:  true,
			Timeout: 600 * time.Millisecond,
		}, &out, &errBuf)
		done <- code
	}()

	time.Sleep(150 * time.Millisecond)
	f, err := os.OpenFile(logPath, os.O_APPEND|os.O_WRONLY, 0o644)
	if err != nil {
		t.Fatal(err)
	}
	_, _ = f.WriteString("appended-live-line api_key=sk-test-1234567890abcdef12345678\n")
	_ = f.Close()

	code := <-done
	if code != 0 {
		t.Fatalf("follow exited with %d stderr=%q", code, errBuf.String())
	}
	text := out.String()
	if !strings.Contains(text, "initial-2") || !strings.Contains(text, "appended-live-line") {
		t.Fatalf("follow output missing expected lines: %q", text)
	}
	if strings.Contains(text, "sk-test-1234567890abcdef12345678") {
		t.Fatalf("follow output leaked API key: %q", text)
	}
}

func TestListPrintsCandidatesWithoutReadingContent(t *testing.T) {
	home := t.TempDir()
	claudeDir := filepath.Join(home, "Library", "Logs", "Claude")
	if err := os.MkdirAll(claudeDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(claudeDir, "main.log"), []byte("DO_NOT_READ_THIS_CONTENT\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	env := Env{GOOS: "darwin", HomeDir: home}
	var out, errBuf bytes.Buffer
	code := Run(context.Background(), env, Options{List: true}, &out, &errBuf)
	if code != 0 {
		t.Fatalf("--list exited %d stderr=%q", code, errBuf.String())
	}
	text := out.String()
	if strings.Contains(text, "DO_NOT_READ_THIS_CONTENT") {
		t.Fatalf("--list must not read file content")
	}
	if !strings.Contains(text, "claude") || !strings.Contains(text, "main.log") || !strings.Contains(text, "not found") {
		t.Fatalf("--list output missing expected entries:\n%s", text)
	}
}

func TestParseArgsFlexibleOrder(t *testing.T) {
	opts, err := ParseArgs([]string{"claude", "-n", "20", "--node", "node-alpha"})
	if err != nil {
		t.Fatalf("ParseArgs failed: %v", err)
	}
	if opts.App != "claude" || opts.Lines != 20 || opts.Node != "node-alpha" {
		t.Fatalf("unexpected opts: %+v", opts)
	}

	opts2, err := ParseArgs([]string{"--list", "--node", "node-beta"})
	if err != nil {
		t.Fatalf("ParseArgs --list failed: %v", err)
	}
	if !opts2.List || opts2.Node != "node-beta" || opts2.Lines != DefaultLines {
		t.Fatalf("unexpected opts2: %+v", opts2)
	}

	opts3, err := ParseArgs([]string{"dialtone-agent", "--file", "t-123", "--follow", "--timeout", "5"})
	if err != nil {
		t.Fatalf("ParseArgs --follow --timeout failed: %v", err)
	}
	if opts3.App != "dialtone-agent" || opts3.File != "t-123" || !opts3.Follow || opts3.Timeout != 5*time.Second {
		t.Fatalf("unexpected opts3: %+v", opts3)
	}
}

func TestRemoteNodeForwardingAndUnreachableError(t *testing.T) {
	var capturedArgs []string
	opts := Options{
		App:   "claude",
		Lines: 5,
		Node:  "node-alpha",
		ExecRunner: func(_ context.Context, _ string, args []string, stdout, _ io.Writer) error {
			capturedArgs = append([]string{}, args...)
			_, _ = fmt.Fprintln(stdout, "remote-log-line-1")
			return nil
		},
	}
	var out, errBuf bytes.Buffer
	code := Run(context.Background(), DefaultEnv(), opts, &out, &errBuf)
	if code != 0 {
		t.Fatalf("remote node exited %d stderr=%q", code, errBuf.String())
	}
	if !strings.Contains(out.String(), "remote-log-line-1") {
		t.Fatalf("expected streamed remote output, got %q", out.String())
	}
	joined := strings.Join(capturedArgs, " ")
	if !strings.Contains(joined, "exec --node node-alpha -- ") ||
		!strings.Contains(joined, `$HOME/.dialtone/bin/dialtone`) ||
		!strings.Contains(joined, "logs claude -n 5") {
		t.Fatalf("unexpected exec args: %q", joined)
	}

	// Unreachable node returns non-zero with clear error
	out.Reset()
	errBuf.Reset()
	failOpts := Options{
		App:   "claude",
		Lines: 5,
		Node:  "unreachable-peer",
		ExecRunner: func(_ context.Context, _ string, _ []string, _, stderr io.Writer) error {
			_, _ = fmt.Fprintln(stderr, "connect timed out")
			return fmt.Errorf("exit status 1")
		},
	}
	code = Run(context.Background(), DefaultEnv(), failOpts, &out, &errBuf)
	if code == 0 {
		t.Fatalf("expected non-zero exit for unreachable node")
	}
	if !strings.Contains(errBuf.String(), "unreachable-peer") {
		t.Fatalf("expected clear error naming unreachable node, got %q", errBuf.String())
	}
}

func TestInstalledNoLogsAndAppScoping(t *testing.T) {
	home := t.TempDir()
	winLocal := filepath.Join(home, "AppData", "Local")
	winRoam := filepath.Join(home, "AppData", "Roaming")

	// grok-bot installed dir exists, but no logs folder
	if err := os.MkdirAll(filepath.Join(winRoam, "Grok Bot"), 0o755); err != nil {
		t.Fatal(err)
	}
	// codex-cli has auth.json at ~/.codex/auth.json and a real log at ~/.codex/log/codex-login.log
	if err := os.MkdirAll(filepath.Join(home, ".codex", "log"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(home, ".codex", "auth.json"), []byte(`{"token":"secret"}`), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(home, ".codex", "other.log"), []byte("should-not-read-root-codex\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(home, ".codex", "log", "codex-login.log"), []byte("codex-cli-ok\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	// dialtone-node: top-level *.log only (must not pick nested subdir log)
	if err := os.MkdirAll(filepath.Join(home, ".dialtone", "nested"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(home, ".dialtone", "daemon.log"), []byte("daemon-top-ok\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	nestedLog := filepath.Join(home, ".dialtone", "nested", "newer.log")
	if err := os.WriteFile(nestedLog, []byte("nested-should-not-win\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	_ = os.Chtimes(filepath.Join(home, ".dialtone", "daemon.log"), time.Now().Add(-time.Hour), time.Now().Add(-time.Hour))

	// agy: log/*.log and top-level cli.log only (not history.jsonl or cache/*.txt)
	if err := os.MkdirAll(filepath.Join(home, ".gemini", "antigravity-cli", "log"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(home, ".gemini", "antigravity-cli", "cache"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(home, ".gemini", "antigravity-cli", "cache", "id.txt"), []byte("cache-should-skip\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(home, ".gemini", "antigravity-cli", "log", "cli-20261206.log"), []byte("agy-log-ok\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	env := Env{GOOS: "windows", HomeDir: home, LocalAppData: winLocal, AppData: winRoam}

	// grok-bot: installed but no logs
	var out, errBuf bytes.Buffer
	code := Run(context.Background(), env, Options{App: "grok-bot", Lines: 10}, &out, &errBuf)
	if code != 0 || !strings.Contains(out.String(), "installed") || !strings.Contains(out.String(), "no log") {
		t.Fatalf("expected installed-no-logs for grok-bot, code=%d out=%q err=%q", code, out.String(), errBuf.String())
	}

	// codex-cli
	out.Reset()
	errBuf.Reset()
	code = Run(context.Background(), env, Options{App: "codex-cli", Lines: 10}, &out, &errBuf)
	if code != 0 || !strings.Contains(out.String(), "codex-cli-ok") || strings.Contains(out.String(), "should-not-read") {
		t.Fatalf("unexpected codex-cli output: code=%d out=%q err=%q", code, out.String(), errBuf.String())
	}

	// dialtone-node
	out.Reset()
	errBuf.Reset()
	code = Run(context.Background(), env, Options{App: "dialtone-node", Lines: 10}, &out, &errBuf)
	if code != 0 || !strings.Contains(out.String(), "daemon-top-ok") || strings.Contains(out.String(), "nested-should-not-win") {
		t.Fatalf("unexpected dialtone-node output: code=%d out=%q err=%q", code, out.String(), errBuf.String())
	}

	// agy + alias antigravity-cli
	out.Reset()
	errBuf.Reset()
	code = Run(context.Background(), env, Options{App: "antigravity-cli", Lines: 10}, &out, &errBuf)
	if code != 0 || !strings.Contains(out.String(), "agy-log-ok") {
		t.Fatalf("unexpected agy output: code=%d out=%q err=%q", code, out.String(), errBuf.String())
	}

	// gemini-cli: no ~/.gemini/logs folder -> not installed
	out.Reset()
	errBuf.Reset()
	code = Run(context.Background(), env, Options{App: "gemini-cli", Lines: 10}, &out, &errBuf)
	if code != 0 || !strings.Contains(out.String(), "not installed") {
		t.Fatalf("expected not installed for gemini-cli, code=%d out=%q err=%q", code, out.String(), errBuf.String())
	}
}

func TestAdbSimServeAndMetaquestRobotLogs(t *testing.T) {
	for _, goos := range []string{"windows", "darwin", "linux"} {
		t.Run(goos, func(t *testing.T) {
			home := t.TempDir()
			env := Env{
				GOOS:         goos,
				HomeDir:      home,
				LocalAppData: filepath.Join(home, "AppData", "Local"),
				AppData:      filepath.Join(home, "AppData", "Roaming"),
			}

			job1 := filepath.Join(home, "agy-jobs", "gb124-quest-app")
			job2 := filepath.Join(home, "agy-jobs", "gb200-generic-job")
			robotLogs1 := filepath.Join(job1, "metaquest-robot", "logs")
			robotLogs2 := filepath.Join(job2, "metaquest-robot", "logs")
			for _, d := range []string{robotLogs1, robotLogs2} {
				if err := os.MkdirAll(d, 0o755); err != nil {
					t.Fatal(err)
				}
			}

			now := time.Now()

			// Unrelated files in job folders must never match adb or sim-serve.
			promptFile := filepath.Join(job2, "prompt.txt")
			if err := os.WriteFile(promptFile, []byte("UNRELATED_PROMPT_FILE\n"), 0o644); err != nil {
				t.Fatal(err)
			}
			_ = os.Chtimes(promptFile, now.Add(time.Hour), now.Add(time.Hour))

			// adb / logcat files (.txt)
			logcatOld := filepath.Join(job1, "logcat.txt")
			logcatPid := filepath.Join(job1, "logcat-pid.txt")
			logcatNew := filepath.Join(job2, "logcat-all.txt")
			if err := os.WriteFile(logcatOld, []byte("--------- beginning of main\n12-07 11:00:00.001 I/MetaquestRobot( 7352): old-logcat-line\n"), 0o644); err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(logcatPid, []byte("--------- beginning of main\n12-07 11:10:00.002 I/MetaquestRobot( 7352): pid-specific-line\n"), 0o644); err != nil {
				t.Fatal(err)
			}
			logcatNewBody := strings.Join([]string{
				"--------- beginning of main",
				"12-07 11:21:17.383 I/MetaquestRobot( 7352): line-1",
				"12-07 11:21:18.000 I/MetaquestRobot( 7352): Authorization: Bearer quest_secret_bearer_987654321",
				"12-07 11:21:19.123 I/MetaquestRobot( 7352): newest-logcat-tail api_key=sk-quest-1234567890abcdef12345678",
			}, "\n") + "\n"
			if err := os.WriteFile(logcatNew, []byte(logcatNewBody), 0o644); err != nil {
				t.Fatal(err)
			}
			_ = os.Chtimes(logcatOld, now.Add(-30*time.Minute), now.Add(-30*time.Minute))
			_ = os.Chtimes(logcatPid, now.Add(-15*time.Minute), now.Add(-15*time.Minute))
			_ = os.Chtimes(logcatNew, now.Add(-1*time.Minute), now.Add(-1*time.Minute))

			// sim-serve files (.out.log, .err.log)
			simOut := filepath.Join(job1, "sim-serve.out.log")
			simErr := filepath.Join(job1, "sim-serve.err.log")
			if err := os.WriteFile(simOut, []byte("sim-serve stdout ready on :8080\n"), 0o644); err != nil {
				t.Fatal(err)
			}
			simErrBody := strings.Join([]string{
				"sim-serve err line 1",
				"sim-serve auth failed token=sim_secret_tok_abcdef123456",
				"sim-serve newest err tail",
			}, "\n") + "\n"
			if err := os.WriteFile(simErr, []byte(simErrBody), 0o644); err != nil {
				t.Fatal(err)
			}
			_ = os.Chtimes(simOut, now.Add(-20*time.Minute), now.Add(-20*time.Minute))
			_ = os.Chtimes(simErr, now.Add(-2*time.Minute), now.Add(-2*time.Minute))

			// metaquest-robot per-run hashed logs
			robotOld := filepath.Join(robotLogs1, "3a9f1c2e.log")
			robotNew := filepath.Join(robotLogs2, "9b8e7d6c.log")
			if err := os.WriteFile(robotOld, []byte("metaquest-robot old run\n"), 0o644); err != nil {
				t.Fatal(err)
			}
			robotNewBody := strings.Join([]string{
				"metaquest-robot run boot",
				"connecting db_password=robot_super_secret_pw",
				"metaquest-robot newest run tail",
			}, "\n") + "\n"
			if err := os.WriteFile(robotNew, []byte(robotNewBody), 0o644); err != nil {
				t.Fatal(err)
			}
			_ = os.Chtimes(robotOld, now.Add(-25*time.Minute), now.Add(-25*time.Minute))
			_ = os.Chtimes(robotNew, now.Add(-3*time.Minute), now.Add(-3*time.Minute))

			// 1. Assert newest file resolution for each app
			adbSpec, _ := ResolveApp("adb")
			gotAdb, err := FindNewestLog(env, adbSpec)
			if err != nil || gotAdb != logcatNew {
				t.Fatalf("adb FindNewestLog got=%q err=%v want=%q", gotAdb, err, logcatNew)
			}
			simSpec, _ := ResolveApp("sim-serve")
			gotSim, err := FindNewestLog(env, simSpec)
			if err != nil || gotSim != simErr {
				t.Fatalf("sim-serve FindNewestLog got=%q err=%v want=%q", gotSim, err, simErr)
			}
			robotSpec, _ := ResolveApp("metaquest-robot")
			gotRobot, err := FindNewestLog(env, robotSpec)
			if err != nil || gotRobot != robotNew {
				t.Fatalf("metaquest-robot FindNewestLog got=%q err=%v want=%q", gotRobot, err, robotNew)
			}

			// 2. Assert Run prints tail and applies redaction for adb and alias logcat
			for _, appArg := range []string{"adb", "logcat"} {
				var out, errBuf bytes.Buffer
				code := Run(context.Background(), env, Options{App: appArg, Lines: 2}, &out, &errBuf)
				if code != 0 {
					t.Fatalf("Run(%q) exit=%d stderr=%q", appArg, code, errBuf.String())
				}
				text := out.String()
				if !strings.Contains(text, "newest-logcat-tail") || strings.Contains(text, "beginning of main") {
					t.Fatalf("Run(%q) expected 2-line tail, got:\n%s", appArg, text)
				}
				if strings.Contains(text, "UNRELATED_PROMPT_FILE") {
					t.Fatalf("Run(%q) matched unrelated prompt.txt:\n%s", appArg, text)
				}
				if strings.Contains(text, "quest_secret_bearer_987654321") || strings.Contains(text, "sk-quest-1234567890abcdef12345678") {
					t.Fatalf("Run(%q) leaked secret:\n%s", appArg, text)
				}
				if !strings.Contains(text, "[redacted]") {
					t.Fatalf("Run(%q) missing [redacted] marker:\n%s", appArg, text)
				}
			}

			// 3. Assert --file selects specific logcat file
			{
				var out, errBuf bytes.Buffer
				code := Run(context.Background(), env, Options{App: "adb", File: "logcat-pid.txt", Lines: 10}, &out, &errBuf)
				if code != 0 || !strings.Contains(out.String(), "pid-specific-line") {
					t.Fatalf("adb --file logcat-pid.txt exit=%d out=%q err=%q", code, out.String(), errBuf.String())
				}
			}

			// 4. Assert sim-serve Run prints tail and redacts secrets
			{
				var out, errBuf bytes.Buffer
				code := Run(context.Background(), env, Options{App: "sim-serve", Lines: 2}, &out, &errBuf)
				if code != 0 {
					t.Fatalf("Run(sim-serve) exit=%d stderr=%q", code, errBuf.String())
				}
				text := out.String()
				if !strings.Contains(text, "sim-serve newest err tail") || strings.Contains(text, "sim-serve err line 1") {
					t.Fatalf("Run(sim-serve) expected 2-line tail, got:\n%s", text)
				}
				if strings.Contains(text, "sim_secret_tok_abcdef123456") || !strings.Contains(text, "[redacted]") {
					t.Fatalf("Run(sim-serve) redaction failed:\n%s", text)
				}
			}

			// 5. Assert metaquest-robot Run prints tail and redacts secrets
			{
				var out, errBuf bytes.Buffer
				code := Run(context.Background(), env, Options{App: "metaquest-robot", Lines: 2}, &out, &errBuf)
				if code != 0 {
					t.Fatalf("Run(metaquest-robot) exit=%d stderr=%q", code, errBuf.String())
				}
				text := out.String()
				if !strings.Contains(text, "metaquest-robot newest run tail") || strings.Contains(text, "metaquest-robot run boot") {
					t.Fatalf("Run(metaquest-robot) expected 2-line tail, got:\n%s", text)
				}
				if strings.Contains(text, "robot_super_secret_pw") || !strings.Contains(text, "[redacted]") {
					t.Fatalf("Run(metaquest-robot) redaction failed:\n%s", text)
				}
			}

			// 6. Assert --list shows new apps and resolved newest logs without reading contents
			{
				var out, errBuf bytes.Buffer
				code := Run(context.Background(), env, Options{List: true}, &out, &errBuf)
				if code != 0 {
					t.Fatalf("--list exit=%d stderr=%q", code, errBuf.String())
				}
				text := out.String()
				for _, want := range []string{"adb (aliases: logcat)", "sim-serve", "metaquest-robot", logcatNew, simErr, robotNew} {
					if !strings.Contains(text, want) {
						t.Fatalf("--list missing %q:\n%s", want, text)
					}
				}
				if strings.Contains(text, "newest-logcat-tail") || strings.Contains(text, "sim-serve newest err tail") {
					t.Fatalf("--list must not read file contents")
				}
			}
		})
	}
}
