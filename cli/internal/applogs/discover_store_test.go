package applogs

import (
	"bytes"
	"context"
	"encoding/json"
	"io"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func TestAllAIToolsAndOSAppResolution(t *testing.T) {
	cases := map[string]string{
		"grok-bot":      "grok-bot",
		"grok-cli":      "grok-cli",
		"grok-build":    "grok-cli",
		"grok":          "grok-cli",
		"grok-code":     "grok-cli",
		"codex-cli":     "codex-cli",
		"chatgpt":       "chatgpt",
		"codex":         "chatgpt",
		"codex-desktop": "chatgpt",
		"claude":        "claude",
		"claude-code":   "claude-code",
		"claude-cli":    "claude-code",
		"antigravity":   "antigravity",
		"agy":           "agy",
		"os":            "os",
		"system":        "os",
		"syslog":        "os",
	}
	for input, want := range cases {
		spec, ok := ResolveApp(input)
		if !ok {
			t.Fatalf("ResolveApp(%q) failed, expected %q", input, want)
		}
		if spec.Name != want {
			t.Fatalf("ResolveApp(%q) = %q, want %q", input, spec.Name, want)
		}
	}

	// Verify grok-cli is included in AgentAppNames so `dialtone logs agent` pulls it by default.
	foundGrokCLI := false
	for _, name := range AgentAppNames() {
		if name == "grok-cli" {
			foundGrokCLI = true
		}
	}
	if !foundGrokCLI {
		t.Fatalf("expected grok-cli in AgentAppNames(), got %v", AgentAppNames())
	}

	// Verify Linux path rules never leak macOS ~/Library/ paths.
	for i := range Apps {
		spec := &Apps[i]
		for _, rule := range spec.PathRulesForOS("linux") {
			if strings.Contains(rule.Template, "Library/") {
				t.Fatalf("app %q linux path rule leaked macOS path: %q", spec.Name, rule.Template)
			}
		}
	}
}

func TestDynamicCustomInstallLocationDiscovery(t *testing.T) {
	tmp := t.TempDir()
	home := filepath.Join(tmp, "home")
	customGrok := filepath.Join(tmp, "opt", "custom-grok")
	customCodex := filepath.Join(tmp, "srv", "codex-home")
	customClaude := filepath.Join(tmp, "srv", "claude-cfg")
	customXDG := filepath.Join(tmp, "xdg-cfg")
	customExtra := filepath.Join(tmp, "extra-apps")
	customDirect := filepath.Join(tmp, "direct-grok-logs")

	writeFile := func(p, body string) {
		t.Helper()
		if err := os.MkdirAll(filepath.Dir(p), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(p, []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
	}

	writeFile(filepath.Join(customGrok, "logs", "unified.jsonl"), `{"ts":"2026-12-08T10:00:00Z","msg":"grok build ok"}`+"\n")
	writeFile(filepath.Join(customCodex, "sessions", "2026", "rollout.jsonl"), `{"ts":"2026-12-08T10:01:00Z","msg":"codex session"}`+"\n")
	writeFile(filepath.Join(customClaude, "projects", "sess.jsonl"), `{"timestamp":"2026-12-08T10:02:00Z","type":"assistant","message":{"content":[{"type":"text","text":"claude ready"}]}}`+"\n")
	writeFile(filepath.Join(customXDG, "claude", "logs", "desktop.log"), "2026-12-08T10:03:00Z claude desktop\n")
	writeFile(filepath.Join(customExtra, "chatgpt", "logs", "chat.log"), "2026-12-08T10:04:00Z chatgpt desktop\n")
	writeFile(filepath.Join(customDirect, "override.log"), "2026-12-08T10:05:00Z direct override\n")

	env := Env{
		GOOS:    "linux",
		HomeDir: home,
		EnvMap: map[string]string{
			"GROK_HOME":                  customGrok,
			"CODEX_HOME":                 customCodex,
			"CLAUDE_CONFIG_DIR":          customClaude,
			"XDG_CONFIG_HOME":            customXDG,
			"DIALTONE_LOGS_EXTRA_ROOTS":  customExtra,
			"DIALTONE_LOGS_GROK_CLI_DIR": customDirect,
		},
	}

	checks := []struct {
		app      string
		wantPart string
	}{
		{"grok-cli", "override.log"},
		{"grok-cli", "unified.jsonl"},
		{"codex-cli", "rollout.jsonl"},
		{"claude-code", "sess.jsonl"},
		{"claude", "desktop.log"},
		{"chatgpt", "chat.log"},
	}

	for _, tc := range checks {
		spec, ok := ResolveApp(tc.app)
		if !ok {
			t.Fatalf("ResolveApp(%q) failed", tc.app)
		}
		found := DiscoverLogs(env, spec, false)
		matched := false
		for _, c := range found {
			if strings.HasSuffix(c.path, tc.wantPart) {
				matched = true
				break
			}
		}
		if !matched {
			t.Fatalf("app %q did not dynamically discover %q; got %+v", tc.app, tc.wantPart, found)
		}
	}
}

func TestDiscoverCommandReadOnlyAndCategories(t *testing.T) {
	tmp := t.TempDir()
	home := filepath.Join(tmp, "home")
	customOSDir := filepath.Join(tmp, "var-log")

	mustWrite := func(p, body string) {
		t.Helper()
		if err := os.MkdirAll(filepath.Dir(p), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(p, []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
	}

	mustWrite(filepath.Join(home, ".grok", "logs", "unified.jsonl"), `{"msg":"grok-cli ok"}`+"\n")
	mustWrite(filepath.Join(home, ".grokbot", "local-exec-daemon.log"), "daemon ok\n")
	mustWrite(filepath.Join(home, ".codex", "sessions", "2026", "s1.jsonl"), `{"msg":"codex ok"}`+"\n")
	mustWrite(filepath.Join(customOSDir, "system.log"), "Dec  8 10:00:00 node-a kernel: ok\n")

	env := Env{
		GOOS:    "darwin",
		HomeDir: home,
		EnvMap: map[string]string{
			"DIALTONE_LOGS_OS_DIR": customOSDir,
		},
	}

	indexDir := filepath.Join(home, ".dialtone", "logs-index")
	opts, err := ParseArgs([]string{"discover", "--host", "node-a", "--json"})
	if err != nil {
		t.Fatal(err)
	}
	opts.IndexDir = indexDir

	var out, errBuf bytes.Buffer
	if code := Run(context.Background(), env, opts, &out, &errBuf); code != 0 {
		t.Fatalf("discover failed code=%d stderr=%s", code, errBuf.String())
	}

	var rep DiscoverReport
	if err := json.Unmarshal(out.Bytes(), &rep); err != nil {
		t.Fatalf("unmarshal discover report: %v\nraw=%s", err, out.String())
	}
	if rep.Schema != "dialtone.logs.discover.v1" || rep.Host != "node-a" {
		t.Fatalf("unexpected report header: %+v", rep)
	}
	byApp := map[string]DiscoveredSource{}
	for _, s := range rep.Sources {
		byApp[s.App] = s
	}
	for _, wantApp := range []string{"grok-cli", "grok-bot", "codex-cli", "os"} {
		src, ok := byApp[wantApp]
		if !ok || src.FileCount < 1 {
			t.Fatalf("expected %q to be discovered with >=1 file, got %+v", wantApp, src)
		}
	}

	// Verify discover is strictly read-only and created no index or chunk storage.
	if _, err := os.Stat(indexDir); !os.IsNotExist(err) {
		t.Fatalf("discover must not create storage at %s", indexDir)
	}

	// Verify category filtering (--category os).
	osOpts, err := ParseArgs([]string{"discover", "--category", "os", "--json"})
	if err != nil {
		t.Fatal(err)
	}
	out.Reset()
	errBuf.Reset()
	if code := Run(context.Background(), env, osOpts, &out, &errBuf); code != 0 {
		t.Fatalf("discover --category os failed code=%d stderr=%s", code, errBuf.String())
	}
	var osRep DiscoverReport
	if err := json.Unmarshal(out.Bytes(), &osRep); err != nil {
		t.Fatal(err)
	}
	if len(osRep.Sources) != 1 || osRep.Sources[0].App != "os" {
		t.Fatalf("expected only os source for --category os, got %+v", osRep.Sources)
	}
}

func TestStoreCommandDryRunAndBlobStorage(t *testing.T) {
	tmp := t.TempDir()
	home := filepath.Join(tmp, "home")
	customOSDir := filepath.Join(tmp, "var-log")
	fixedNow := time.Date(2026, 12, 8, 12, 0, 0, 0, time.UTC)

	mustWrite := func(p, body string) {
		t.Helper()
		if err := os.MkdirAll(filepath.Dir(p), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(p, []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
		_ = os.Chtimes(p, fixedNow.Add(-5*time.Minute), fixedNow.Add(-5*time.Minute))
	}

	mustWrite(
		filepath.Join(home, ".grok", "logs", "unified.jsonl"),
		"2026-12-08T11:55:00Z grok-cli running with Bearer sk-ant-secret1234567890abcdef\n",
	)
	mustWrite(
		filepath.Join(customOSDir, "system.log"),
		"2026-12-08T11:56:00Z kernel thermal ok\n",
	)

	env := Env{
		GOOS:    "darwin",
		HomeDir: home,
		EnvMap: map[string]string{
			"DIALTONE_LOGS_OS_DIR": customOSDir,
		},
	}
	indexDir := filepath.Join(home, ".dialtone", "logs-index")
	blobs := newFakeBlobStore()

	// 1. Dry-run must pull/hash without writing chunks or sharing blobs.
	dryOpts, err := ParseArgs([]string{"store", "--since", "20m", "--local", "--include-os", "--dry-run", "--host", "node-a", "--index-dir", indexDir, "--json"})
	if err != nil {
		t.Fatal(err)
	}
	dryOpts.BlobClient = blobs
	dryOpts.NowFunc = func() time.Time { return fixedNow }

	var out, errBuf bytes.Buffer
	if code := Run(context.Background(), env, dryOpts, &out, &errBuf); code != 0 {
		t.Fatalf("store --dry-run failed code=%d stderr=%s", code, errBuf.String())
	}
	var dryRep StoreReport
	if err := json.Unmarshal(out.Bytes(), &dryRep); err != nil {
		t.Fatalf("decode dry-run report: %v\nraw=%s", err, out.String())
	}
	if !dryRep.DryRun || dryRep.LineCount != 2 || dryRep.BlobTicket != "" || dryRep.ChunkPath != "" {
		t.Fatalf("unexpected dry-run report: %+v", dryRep)
	}
	if _, err := os.Stat(indexDir); !os.IsNotExist(err) {
		t.Fatalf("dry-run store must not create %s", indexDir)
	}

	// 2. Real store writes redacted chunk, shares blob, and merges ChunkRecord into index.jsonl.
	storeOpts, err := ParseArgs([]string{"store", "--since", "20m", "--local", "--include-os", "--host", "node-a", "--index-dir", indexDir, "--json"})
	if err != nil {
		t.Fatal(err)
	}
	storeOpts.BlobClient = blobs
	storeOpts.NowFunc = func() time.Time { return fixedNow }

	out.Reset()
	errBuf.Reset()
	if code := Run(context.Background(), env, storeOpts, &out, &errBuf); code != 0 {
		t.Fatalf("store failed code=%d stderr=%s", code, errBuf.String())
	}
	var rep StoreReport
	if err := json.Unmarshal(out.Bytes(), &rep); err != nil {
		t.Fatalf("decode store report: %v\nraw=%s", err, out.String())
	}
	if rep.DryRun || rep.LineCount != 2 || rep.SHA256 != dryRep.SHA256 || !strings.HasPrefix(rep.BlobTicket, "iroh-blobs://ticket/") {
		t.Fatalf("unexpected store report: %+v", rep)
	}

	// Verify stored chunk is redacted and contains both grok-cli and os lines.
	chunkBytes, err := os.ReadFile(rep.ChunkPath)
	if err != nil {
		t.Fatalf("read stored chunk: %v", err)
	}
	chunkText := string(chunkBytes)
	if strings.Contains(chunkText, "sk-ant-secret1234567890abcdef") {
		t.Fatalf("stored log blob leaked unredacted secret: %s", chunkText)
	}
	if !strings.Contains(chunkText, "[node-a/grok-cli]") || !strings.Contains(chunkText, "[node-a/os]") {
		t.Fatalf("stored log blob missing expected sources: %s", chunkText)
	}

	// Verify index.jsonl recorded the stored bundle.
	recs, err := NewIndexStore(indexDir).Load()
	if err != nil {
		t.Fatal(err)
	}
	if len(recs) != 1 || recs[0].SHA256 != rep.SHA256 || recs[0].BlobTicket != rep.BlobTicket {
		t.Fatalf("unexpected index records after store: %+v", recs)
	}
}

func TestInventoryFleetReadOnlyDiscovery(t *testing.T) {
	tmp := t.TempDir()
	home := filepath.Join(tmp, "home")
	if err := os.MkdirAll(filepath.Join(home, ".grok", "logs"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(home, ".grok", "logs", "unified.jsonl"), []byte(`{"msg":"ok"}`+"\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	env := Env{GOOS: "darwin", HomeDir: home}
	fixedNow := time.Date(2026, 12, 8, 12, 0, 0, 0, time.UTC)

	discoverStub := func(ctx context.Context, env Env, opts Options) ([]MeshNode, string, error) {
		return []MeshNode{
			{Name: "node-a", OS: "darwin", Local: true},
			{Name: "node-b", OS: "windows", Local: false},
			{Name: "node-c", OS: "linux", Local: false},
			{Name: "node-d", OS: "linux", Local: false},
		}, "node-a", nil
	}

	execStub := func(ctx context.Context, dialtoneBin string, args []string, stdout, stderr io.Writer) error {
		node := ""
		for i := 0; i+1 < len(args); i++ {
			if args[i] == "--node" {
				node = args[i+1]
			}
		}
		switch node {
		case "node-b":
			rep := DiscoverReport{
				Schema:      "dialtone.logs.discover.v1",
				Host:        "node-b",
				OS:          "windows",
				Category:    "ai",
				GeneratedAt: fixedNow.Format(time.RFC3339),
				Sources: []DiscoveredSource{
					{
						App:          "chatgpt",
						Category:     "desktop",
						Provider:     "openai",
						Installed:    true,
						FileCount:    12,
						NewestFile:   `C:\Users\dev\AppData\Local\Codex\Logs\codex.log`,
						LastModified: "2026-12-08T11:55:00Z",
					},
				},
			}
			return json.NewEncoder(stdout).Encode(rep)
		case "node-c":
			rep := DiscoverReport{
				Schema:      "dialtone.logs.discover.v1",
				Host:        "node-c",
				OS:          "linux",
				Category:    "ai",
				GeneratedAt: fixedNow.Format(time.RFC3339),
				Sources: []DiscoveredSource{
					{
						App:       "claude-code",
						Category:  "cli",
						Provider:  "anthropic",
						Installed: true,
						FileCount: 0,
					},
				},
			}
			return json.NewEncoder(stdout).Encode(rep)
		default:
			_, _ = stderr.Write([]byte("peer offline"))
			return os.ErrDeadlineExceeded
		}
	}

	// 1. JSON mode
	opts, err := ParseArgs([]string{"inventory", "--json"})
	if err != nil {
		t.Fatal(err)
	}
	opts.DiscoverNodes = discoverStub
	opts.ExecRunner = execStub
	opts.NowFunc = func() time.Time { return fixedNow }

	var out, errBuf bytes.Buffer
	if code := Run(context.Background(), env, opts, &out, &errBuf); code != 0 {
		t.Fatalf("inventory --json failed code=%d stderr=%s", code, errBuf.String())
	}
	var fleet FleetDiscoverReport
	if err := json.Unmarshal(out.Bytes(), &fleet); err != nil {
		t.Fatalf("unmarshal fleet report: %v\nraw=%s", err, out.String())
	}
	if fleet.Schema != "dialtone.logs.discover.fleet.v1" || fleet.Category != "ai" || len(fleet.Nodes) != 4 {
		t.Fatalf("unexpected fleet report: %+v", fleet)
	}
	byNode := map[string]FleetDiscoverNode{}
	for _, n := range fleet.Nodes {
		byNode[n.Node] = n
	}
	if byNode["node-a"].Status != "ok" || byNode["node-b"].Status != "ok" || byNode["node-c"].Status != "ok" || byNode["node-d"].Status != "unreachable" {
		t.Fatalf("unexpected node statuses: %+v", byNode)
	}
	if byNode["node-b"].Sources[0].Location != `C:\Users\dev\AppData\Local\Codex\Logs\` {
		t.Fatalf("expected windows parent location, got %q", byNode["node-b"].Sources[0].Location)
	}

	// 2. Human-readable text mode
	txtOpts, err := ParseArgs([]string{"inventory"})
	if err != nil {
		t.Fatal(err)
	}
	txtOpts.DiscoverNodes = discoverStub
	txtOpts.ExecRunner = execStub
	txtOpts.NowFunc = func() time.Time { return fixedNow }

	out.Reset()
	errBuf.Reset()
	if code := Run(context.Background(), env, txtOpts, &out, &errBuf); code != 0 {
		t.Fatalf("inventory text failed code=%d stderr=%s", code, errBuf.String())
	}
	text := out.String()
	for _, want := range []string{
		"Hosts with logs available (2):",
		"node-a (darwin)",
		"grok-cli",
		"node-b (windows)",
		`C:\Users\dev\AppData\Local\Codex\Logs\`,
		"Hosts with no log files yet (1):",
		"node-c",
		"Unreachable hosts (1):",
		"node-d",
		"summary: 3/4 nodes reached, 2 with logs",
	} {
		if !strings.Contains(text, want) {
			t.Fatalf("inventory text missing %q:\n%s", want, text)
		}
	}
}
