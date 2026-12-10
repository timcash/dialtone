package applogs

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"
)

type fakeBlobStore struct {
	mu           sync.Mutex
	byDigest     map[string][]byte
	byTicket     map[string]string
	shareCalls   int
	pullCalls    int
	sharedInputs [][]byte
}

func newFakeBlobStore() *fakeBlobStore {
	return &fakeBlobStore{
		byDigest: map[string][]byte{},
		byTicket: map[string]string{},
	}
}

func (f *fakeBlobStore) Share(_ context.Context, filePath string) (BlobShareResult, error) {
	data, err := os.ReadFile(filePath)
	if err != nil {
		return BlobShareResult{}, err
	}
	sum := sha256.Sum256(data)
	hexHash := hex.EncodeToString(sum[:])
	digest := "sha256:" + hexHash
	ticket := "iroh-blobs://ticket/fake-node-" + hexHash[:16] + "#" + digest

	f.mu.Lock()
	defer f.mu.Unlock()
	f.shareCalls++
	f.byDigest[digest] = append([]byte(nil), data...)
	f.byTicket[ticket] = digest
	f.sharedInputs = append(f.sharedInputs, append([]byte(nil), data...))

	return BlobShareResult{
		Status:     "shared",
		Node:       "test-node",
		Digest:     digest,
		Blake3Hash: "b3-" + hexHash[:16],
		Bytes:      int64(len(data)),
		TicketURI:  ticket,
	}, nil
}

func (f *fakeBlobStore) Pull(_ context.Context, ticketURI string) (BlobPullResult, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.pullCalls++
	digest, ok := f.byTicket[ticketURI]
	if !ok {
		return BlobPullResult{}, fmt.Errorf("ticket not found: %s", ticketURI)
	}
	return BlobPullResult{
		Digest:    digest,
		TicketURI: ticketURI,
		Bytes:     int64(len(f.byDigest[digest])),
		Method:    "fake-memory",
	}, nil
}

func (f *fakeBlobStore) Read(_ context.Context, digest string) ([]byte, error) {
	norm, _, err := NormalizeSHA256Digest(digest)
	if err != nil {
		return nil, err
	}
	f.mu.Lock()
	defer f.mu.Unlock()
	data, ok := f.byDigest[norm]
	if !ok {
		return nil, fmt.Errorf("digest not found: %s", norm)
	}
	return append([]byte(nil), data...), nil
}

func TestCaptureRedactsAllSecretPatternsBeforeChunkWriteAndShare(t *testing.T) {
	home := t.TempDir()
	claudeDir := filepath.Join(home, "Library", "Logs", "Claude")
	if err := os.MkdirAll(claudeDir, 0o755); err != nil {
		t.Fatal(err)
	}

	fakeOpenAI := "sk-proj-FAKE1234567890abcdef1234567890"
	fakeAnthropic := "sk-ant-api03-FAKE9876543210fedcba98765432"
	fakeXAI := "xai-FAKE11223344556677889900aabbcc"
	fakeGoogle := "AIzaSyFAKE1234567890abcdefGHIJKLMNOP"
	fakeGitHub := "ghp_FAKE1234567890abcdef1234567890ab"
	fakeBearer := "FAKE_BEARER_TOKEN_9876543210abcdef"
	fakeCookieHeader := "sid=FAKE_SESSION_COOKIE_ABC123; csrf=FAKE_CSRF_XYZ789"
	fakeSetCookie := "__Host-auth=FAKE_SET_COOKIE_999; HttpOnly; Secure"
	fakeJSONCookie := "FAKE_JSON_COOKIE_VALUE_555"
	fakeJWT := "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJmYWtlLXVzZXIifQ.FAKE_JWT_SIG_1234567890"

	logLines := []string{
		"[2026-12-06 17:00:01 INFO] openai key=" + fakeOpenAI,
		"[2026-12-06 17:00:02 INFO] anthropic raw " + fakeAnthropic,
		"[2026-12-06 17:00:03 INFO] xai key " + fakeXAI,
		"[2026-12-06 17:00:04 INFO] google key " + fakeGoogle,
		"[2026-12-06 17:00:05 INFO] github pat " + fakeGitHub,
		"[2026-12-06 17:00:06 INFO] Authorization: Bearer " + fakeBearer,
		"[2026-12-06 17:00:07 INFO] Cookie: " + fakeCookieHeader,
		"[2026-12-06 17:00:08 INFO] Set-Cookie: " + fakeSetCookie,
		`[2026-12-06 17:00:09 INFO] {"cookie": "` + fakeJSONCookie + `", "status": "ok"}`,
		"[2026-12-06 17:00:10 INFO] jwt=" + fakeJWT,
		"[2026-12-06 17:00:11 INFO] normal line preserved",
	}
	if err := os.WriteFile(filepath.Join(claudeDir, "main.log"), []byte(strings.Join(logLines, "\n")+"\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	env := Env{GOOS: "darwin", HomeDir: home}
	blobs := newFakeBlobStore()
	indexDir := filepath.Join(home, ".dialtone", "logs-index")

	opts, err := ParseArgs([]string{"capture", "--apps", "claude", "-n", "50", "--host", "test-host", "--index-dir", indexDir})
	if err != nil {
		t.Fatalf("ParseArgs failed: %v", err)
	}
	opts.BlobClient = blobs
	opts.NowFunc = func() time.Time { return time.Date(2026, 12, 6, 18, 0, 0, 0, time.UTC) }

	var out, errBuf bytes.Buffer
	code := Run(context.Background(), env, opts, &out, &errBuf)
	if code != 0 {
		t.Fatalf("capture exited %d stderr=%s stdout=%s", code, errBuf.String(), out.String())
	}

	// Verify chunk file on disk and every shared blob payload contain zero secrets.
	chunkFiles, err := filepath.Glob(filepath.Join(indexDir, "chunks", "*.log"))
	if err != nil || len(chunkFiles) != 1 {
		t.Fatalf("expected 1 chunk file, got %v err=%v", chunkFiles, err)
	}
	chunkBytes, err := os.ReadFile(chunkFiles[0])
	if err != nil {
		t.Fatal(err)
	}
	chunkText := string(chunkBytes)

	allFakeSecrets := []string{
		fakeOpenAI,
		fakeAnthropic,
		fakeXAI,
		fakeGoogle,
		fakeGitHub,
		fakeBearer,
		"FAKE_SESSION_COOKIE_ABC123",
		"FAKE_CSRF_XYZ789",
		"FAKE_SET_COOKIE_999",
		fakeJSONCookie,
		fakeJWT,
		"FAKE_JWT_SIG_1234567890",
	}
	for _, secret := range allFakeSecrets {
		if strings.Contains(chunkText, secret) {
			t.Fatalf("secret %q leaked into chunk file:\n%s", secret, chunkText)
		}
		for i, shared := range blobs.sharedInputs {
			if strings.Contains(string(shared), secret) {
				t.Fatalf("secret %q leaked into shared blob #%d", secret, i)
			}
		}
	}
	if !strings.Contains(chunkText, "normal line preserved") {
		t.Fatalf("expected non-secret line preserved in chunk:\n%s", chunkText)
	}
	if !strings.Contains(chunkText, "[redacted]") {
		t.Fatalf("expected [redacted] marker in chunk:\n%s", chunkText)
	}
}

func TestCaptureMetadataProviderModelAndTimestamps(t *testing.T) {
	home := t.TempDir()
	winLocal := filepath.Join(home, "AppData", "Local")
	winRoam := filepath.Join(home, "AppData", "Roaming")

	// claude-code JSONL with model field
	ccDir := filepath.Join(home, ".claude", "projects", "demo")
	if err := os.MkdirAll(ccDir, 0o755); err != nil {
		t.Fatal(err)
	}
	ccContent := strings.Join([]string{
		`{"timestamp":"2026-12-06T20:00:01Z","type":"user","message":{"role":"user","content":"hello"}}`,
		`{"timestamp":"2026-12-06T20:00:05Z","type":"assistant","message":{"role":"assistant","model":"claude-opus-5-5","content":[{"type":"text","text":"hi there"}]}}`,
	}, "\n") + "\n"
	if err := os.WriteFile(filepath.Join(ccDir, "sess.jsonl"), []byte(ccContent), 0o644); err != nil {
		t.Fatal(err)
	}

	// agy glog log with gemini-4-neon-high
	agyDir := filepath.Join(home, ".gemini", "antigravity-cli")
	if err := os.MkdirAll(agyDir, 0o755); err != nil {
		t.Fatal(err)
	}
	agyContent := strings.Join([]string{
		"I1206 17:46:42.100000 864 main.go:10] model gemini-4-neon-high selected",
		"I1206 17:47:00.200000 864 main.go:20] request finished",
	}, "\n") + "\n"
	agyPath := filepath.Join(agyDir, "cli.log")
	if err := os.WriteFile(agyPath, []byte(agyContent), 0o644); err != nil {
		t.Fatal(err)
	}
	fixedTime := time.Date(2026, 12, 6, 18, 0, 0, 0, time.UTC)
	_ = os.Chtimes(agyPath, fixedTime, fixedTime)

	// codex-cli log with gpt-5.2-codex
	codexDir := filepath.Join(home, ".codex", "log")
	if err := os.MkdirAll(codexDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(codexDir, "codex.log"), []byte("2026-12-06T19:00:00Z INFO running model=gpt-5.2-codex\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	// grok-bot log with grok-4
	grokDir := filepath.Join(winRoam, "Grok Bot", "logs")
	if err := os.MkdirAll(grokDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(grokDir, "main.log"), []byte("2026-12-06T19:30:00Z INFO active model grok-4\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	// dialtone-node log with no model and no timestamp
	dtDir := filepath.Join(home, ".dialtone")
	if err := os.MkdirAll(dtDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dtDir, "daemon.log"), []byte("[probe] #1 3/3 ok\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	env := Env{GOOS: "windows", HomeDir: home, LocalAppData: winLocal, AppData: winRoam}
	blobs := newFakeBlobStore()
	indexDir := filepath.Join(home, ".dialtone", "logs-index")

	opts, err := ParseArgs([]string{"capture", "--apps", "all", "-n", "200", "--host", "node-a", "--index-dir", indexDir})
	if err != nil {
		t.Fatal(err)
	}
	opts.BlobClient = blobs
	opts.NowFunc = func() time.Time { return fixedTime }

	var out, errBuf bytes.Buffer
	if code := Run(context.Background(), env, opts, &out, &errBuf); code != 0 {
		t.Fatalf("capture failed code=%d stderr=%s stdout=%s", code, errBuf.String(), out.String())
	}

	store := NewIndexStore(indexDir)
	recs, err := store.Load()
	if err != nil {
		t.Fatal(err)
	}
	if len(recs) != 5 {
		t.Fatalf("expected 5 captured records (other apps skipped cleanly), got %d: %+v", len(recs), recs)
	}

	byApp := map[string]ChunkRecord{}
	for _, r := range recs {
		byApp[r.App] = r
		if r.Host != "node-a" {
			t.Fatalf("expected host node-a, got %q", r.Host)
		}
		if r.SHA256 == "" || len(r.SHA256) != 64 {
			t.Fatalf("invalid sha256 for %s: %q", r.App, r.SHA256)
		}
		if !strings.HasPrefix(r.BlobTicket, "iroh-blobs://ticket/") {
			t.Fatalf("missing blob ticket for %s: %q", r.App, r.BlobTicket)
		}
		if r.BlobHash == "" {
			t.Fatalf("missing blob_hash for %s", r.App)
		}
		if r.CapturedAt != "2026-12-06T18:00:00Z" {
			t.Fatalf("unexpected captured_at for %s: %q", r.App, r.CapturedAt)
		}
		if r.LineCount <= 0 || r.ByteSize <= 0 {
			t.Fatalf("invalid line_count/byte_size for %s: %+v", r.App, r)
		}
	}

	if got := byApp["claude-code"]; got.Provider != "anthropic" || got.Model != "claude-opus-5-5" || got.FirstTimestamp != "2026-12-06T20:00:01Z" || got.LastTimestamp != "2026-12-06T20:00:05Z" {
		t.Fatalf("unexpected claude-code record: %+v", got)
	}
	if got := byApp["agy"]; got.Provider != "google" || got.Model != "gemini-4-neon-high" || got.FirstTimestamp == "" || got.LastTimestamp == "" {
		t.Fatalf("unexpected agy record: %+v", got)
	}
	if got := byApp["codex-cli"]; got.Provider != "openai" || got.Model != "gpt-5.2-codex" {
		t.Fatalf("unexpected codex-cli record: %+v", got)
	}
	if got := byApp["grok-bot"]; got.Provider != "x" || got.Model != "grok-4" {
		t.Fatalf("unexpected grok-bot record: %+v", got)
	}
	if got := byApp["dialtone-node"]; got.Provider != "dialtone" || got.Model != "unknown" {
		t.Fatalf("unexpected dialtone-node record: %+v", got)
	}

	// Verify human-readable model label parsing (as emitted by agy model_config_manager)
	labelModel := ExtractModel(nil, []string{
		`I1206 17:52:24.757510 1 model_config_manager.go:375] Propagating selected model override to backend: label="Gemini 4 Neon (High)"`,
	})
	if labelModel != "gemini-4-neon-high" {
		t.Fatalf("expected gemini-4-neon-high from label, got %q", labelModel)
	}

	// Verify manifest ticket file was written
	ticketBytes, err := os.ReadFile(store.ManifestTicketPath())
	if err != nil || !strings.HasPrefix(strings.TrimSpace(string(ticketBytes)), "iroh-blobs://ticket/") {
		t.Fatalf("expected published manifest ticket, got %q err=%v", string(ticketBytes), err)
	}
}

func TestCaptureDryRunAndLoopMode(t *testing.T) {
	home := t.TempDir()
	claudeDir := filepath.Join(home, "Library", "Logs", "Claude")
	if err := os.MkdirAll(claudeDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(claudeDir, "main.log"), []byte("[2026-12-06 10:00:00] hello\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	env := Env{GOOS: "darwin", HomeDir: home}
	indexDir := filepath.Join(home, ".dialtone", "logs-index")
	blobs := newFakeBlobStore()

	// Dry run writes nothing and shares nothing
	opts, err := ParseArgs([]string{"capture", "--apps", "claude", "--dry-run", "--index-dir", indexDir})
	if err != nil {
		t.Fatal(err)
	}
	opts.BlobClient = blobs
	var out, errBuf bytes.Buffer
	if code := Run(context.Background(), env, opts, &out, &errBuf); code != 0 {
		t.Fatalf("dry-run failed: %d %s", code, errBuf.String())
	}
	if blobs.shareCalls != 0 {
		t.Fatalf("dry-run must not share blobs, got %d share calls", blobs.shareCalls)
	}
	if _, err := os.Stat(filepath.Join(indexDir, "index.jsonl")); !os.IsNotExist(err) {
		t.Fatalf("dry-run must not write index.jsonl")
	}

	// Loop mode (--every 25ms) executes >= 2 cycles and exits cleanly on cancel
	loopOpts, err := ParseArgs([]string{"capture", "--apps", "claude", "--every", "25ms", "--index-dir", indexDir, "--host", "loop-node"})
	if err != nil {
		t.Fatal(err)
	}
	loopOpts.BlobClient = blobs
	ctx, cancel := context.WithTimeout(context.Background(), 90*time.Millisecond)
	defer cancel()
	out.Reset()
	errBuf.Reset()
	if code := Run(ctx, env, loopOpts, &out, &errBuf); code != 0 {
		t.Fatalf("loop capture exited %d stderr=%s", code, errBuf.String())
	}
	// Each cycle shares 1 chunk + 1 manifest = 2 shares; >= 2 cycles -> >= 4 share calls.
	if blobs.shareCalls < 4 {
		t.Fatalf("expected at least 2 loop cycles (>=4 shares), got %d shares", blobs.shareCalls)
	}
}

func TestIndexPublishImportSyncQueryAndFetch(t *testing.T) {
	sharedBlobs := newFakeBlobStore()

	// Node A captures claude-code and agy
	homeA := t.TempDir()
	ccDir := filepath.Join(homeA, ".claude", "projects", "p1")
	agyDir := filepath.Join(homeA, ".gemini", "antigravity-cli")
	_ = os.MkdirAll(ccDir, 0o755)
	_ = os.MkdirAll(agyDir, 0o755)
	_ = os.WriteFile(filepath.Join(ccDir, "s1.jsonl"), []byte(`{"timestamp":"2026-12-06T22:00:00Z","type":"assistant","message":{"model":"claude-sonnet-4-6","content":[{"type":"text","text":"node-a claude ok"}]}}`+"\n"), 0o644)
	_ = os.WriteFile(filepath.Join(agyDir, "cli.log"), []byte("2026-12-06T23:00:00Z model=gemini-4-neon-high node-a agy ok\n"), 0o644)

	envA := Env{GOOS: "linux", HomeDir: homeA}
	indexA := filepath.Join(homeA, ".dialtone", "logs-index")
	now := time.Date(2026, 12, 6, 23, 30, 0, 0, time.UTC)

	capOptsA, _ := ParseArgs([]string{"capture", "--apps", "claude-code,agy", "--host", "node-a", "--index-dir", indexA})
	capOptsA.BlobClient = sharedBlobs
	capOptsA.NowFunc = func() time.Time { return now }
	var out, errBuf bytes.Buffer
	if code := Run(context.Background(), envA, capOptsA, &out, &errBuf); code != 0 {
		t.Fatalf("node A capture failed: %d %s", code, errBuf.String())
	}

	// Node A publishes manifest ticket
	pubOpts, _ := ParseArgs([]string{"index", "publish", "--host", "node-a", "--index-dir", indexA})
	pubOpts.BlobClient = sharedBlobs
	pubOpts.NowFunc = func() time.Time { return now }
	out.Reset()
	errBuf.Reset()
	if code := Run(context.Background(), envA, pubOpts, &out, &errBuf); code != 0 {
		t.Fatalf("index publish failed: %d %s", code, errBuf.String())
	}
	manifestTicket := strings.TrimSpace(out.String())
	if !strings.HasPrefix(manifestTicket, "iroh-blobs://ticket/") {
		t.Fatalf("unexpected manifest ticket: %q", manifestTicket)
	}

	// Node B captures its own codex-cli log and imports node-a's manifest
	homeB := t.TempDir()
	codexDir := filepath.Join(homeB, ".codex", "log")
	_ = os.MkdirAll(codexDir, 0o755)
	_ = os.WriteFile(filepath.Join(codexDir, "codex.log"), []byte("2026-12-06T18:00:00Z INFO model=gpt-5 node-b codex ok\n"), 0o644)
	envB := Env{GOOS: "darwin", HomeDir: homeB}
	indexB := filepath.Join(homeB, ".dialtone", "logs-index")

	capOptsB, _ := ParseArgs([]string{"capture", "--apps", "codex-cli", "--host", "node-b", "--index-dir", indexB})
	capOptsB.BlobClient = sharedBlobs
	capOptsB.NowFunc = func() time.Time { return now }
	out.Reset()
	errBuf.Reset()
	if code := Run(context.Background(), envB, capOptsB, &out, &errBuf); code != 0 {
		t.Fatalf("node B capture failed: %d %s", code, errBuf.String())
	}

	// Import manifest into Node B
	impOpts, _ := ParseArgs([]string{"index", "import", manifestTicket, "--index-dir", indexB})
	impOpts.BlobClient = sharedBlobs
	out.Reset()
	errBuf.Reset()
	if code := Run(context.Background(), envB, impOpts, &out, &errBuf); code != 0 {
		t.Fatalf("index import failed: %d %s", code, errBuf.String())
	}
	if !strings.Contains(out.String(), "imported 2 new record(s), skipped 0 duplicate(s); total 3") {
		t.Fatalf("unexpected import output: %q", out.String())
	}

	// Re-importing same manifest dedupes by sha256
	out.Reset()
	errBuf.Reset()
	if code := Run(context.Background(), envB, impOpts, &out, &errBuf); code != 0 {
		t.Fatalf("second index import failed: %d %s", code, errBuf.String())
	}
	if !strings.Contains(out.String(), "imported 0 new record(s), skipped 2 duplicate(s); total 3") {
		t.Fatalf("expected deduplication on re-import, got: %q", out.String())
	}

	// Test index sync --node node-a on Node C
	homeC := t.TempDir()
	envC := Env{GOOS: "linux", HomeDir: homeC}
	indexC := filepath.Join(homeC, ".dialtone", "logs-index")
	syncOpts, _ := ParseArgs([]string{"index", "sync", "--node", "node-a", "--index-dir", indexC})
	syncOpts.BlobClient = sharedBlobs
	syncOpts.ExecRunner = func(_ context.Context, _ string, args []string, stdout, _ io.Writer) error {
		joined := strings.Join(args, " ")
		if !strings.Contains(joined, "exec --node node-a -- ") || !strings.Contains(joined, "logs index publish") {
			return fmt.Errorf("unexpected sync exec args: %v", args)
		}
		_, _ = fmt.Fprintln(stdout, manifestTicket)
		return nil
	}
	out.Reset()
	errBuf.Reset()
	if code := Run(context.Background(), envC, syncOpts, &out, &errBuf); code != 0 {
		t.Fatalf("index sync failed: %d %s", code, errBuf.String())
	}
	if !strings.Contains(out.String(), "imported 2 new record(s)") {
		t.Fatalf("unexpected sync output: %q", out.String())
	}

	// Query Node B with filters, sorting, --desc, --since, --limit, --json
	qOpts, err := ParseArgs([]string{"query", "--since", "2h", "--sort", "time", "--desc", "--json", "--index-dir", indexB})
	if err != nil {
		t.Fatal(err)
	}
	qOpts.NowFunc = func() time.Time { return now }
	out.Reset()
	errBuf.Reset()
	if code := Run(context.Background(), envB, qOpts, &out, &errBuf); code != 0 {
		t.Fatalf("query failed: %d %s", code, errBuf.String())
	}
	var gotRecs []ChunkRecord
	if err := json.Unmarshal(out.Bytes(), &gotRecs); err != nil {
		t.Fatalf("decode query json: %v\n%s", err, out.String())
	}
	// --since 2h from 23:30Z -> cutoff 21:30Z -> includes 23:00 (agy) and 22:00 (claude-code), excludes 18:00 (codex-cli)
	if len(gotRecs) != 2 || gotRecs[0].App != "agy" || gotRecs[1].App != "claude-code" {
		t.Fatalf("unexpected --since 2h --desc results: %+v", gotRecs)
	}

	// Query by provider + host + limit + sort
	qOpts2, _ := ParseArgs([]string{"query", "--host", "node-a", "--provider", "google", "--model", "neon", "--sort", "provider", "--limit", "1", "--index-dir", indexB, "--no-follow"})
	qOpts2.NowFunc = func() time.Time { return now }
	out.Reset()
	errBuf.Reset()
	if code := Run(context.Background(), envB, qOpts2, &out, &errBuf); code != 0 {
		t.Fatalf("query table failed: %d %s", code, errBuf.String())
	}
	if !strings.Contains(out.String(), "gemini-4-neon-high") || !strings.Contains(out.String(), "node-a") {
		t.Fatalf("query table missing expected row:\n%s", out.String())
	}

	// Fetch from Node B using 12-char sha256 prefix of node-a's agy chunk
	agySHA := gotRecs[0].SHA256
	fetchOpts, _ := ParseArgs([]string{"fetch", agySHA[:12], "--index-dir", indexB})
	fetchOpts.BlobClient = sharedBlobs
	out.Reset()
	errBuf.Reset()
	if code := Run(context.Background(), envB, fetchOpts, &out, &errBuf); code != 0 {
		t.Fatalf("fetch by prefix failed: %d %s", code, errBuf.String())
	}
	if !strings.Contains(out.String(), "node-a agy ok") {
		t.Fatalf("fetch content mismatch: %q", out.String())
	}

	// Fetch directly by blob ticket URI
	fetchTicketOpts, _ := ParseArgs([]string{"fetch", gotRecs[1].BlobTicket, "--index-dir", indexB})
	fetchTicketOpts.BlobClient = sharedBlobs
	out.Reset()
	errBuf.Reset()
	if code := Run(context.Background(), envB, fetchTicketOpts, &out, &errBuf); code != 0 {
		t.Fatalf("fetch by ticket failed: %d %s", code, errBuf.String())
	}
	if !strings.Contains(out.String(), "node-a claude ok") {
		t.Fatalf("fetch by ticket content mismatch: %q", out.String())
	}
}

func TestCLIBlobClientReadAndLoopbackValidation(t *testing.T) {
	payload := []byte("redacted-chunk-line-1\nredacted-chunk-line-2\n")
	sum := sha256.Sum256(payload)
	hexHash := hex.EncodeToString(sum[:])
	digest := "sha256:" + hexHash

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/api/blob" || r.URL.Query().Get("digest") != digest {
			http.NotFound(w, r)
			return
		}
		_, _ = w.Write(payload)
	}))
	defer srv.Close()

	client := &CLIBlobClient{
		DialtoneBin: "dialtone",
		ListenAddr:  srv.URL,
		HTTPClient:  srv.Client(),
	}

	got, err := client.Read(context.Background(), hexHash)
	if err != nil {
		t.Fatalf("CLIBlobClient.Read failed: %v", err)
	}
	if !bytes.Equal(got, payload) {
		t.Fatalf("CLIBlobClient.Read mismatch: got %q want %q", string(got), string(payload))
	}

	// Reject non-loopback listen address
	badClient := &CLIBlobClient{ListenAddr: "http://192.168.1.50:8788"}
	if _, err := badClient.Read(context.Background(), hexHash); err == nil {
		t.Fatalf("expected non-loopback address to be rejected")
	}
}

func TestProviderMappingAllApps(t *testing.T) {
	expected := map[string]string{
		"claude":          "anthropic",
		"claude-code":     "anthropic",
		"chatgpt":         "openai",
		"codex":           "openai",
		"codex-cli":       "openai",
		"grok-bot":        "x",
		"antigravity":     "google",
		"agy":             "google",
		"antigravity-cli": "google",
		"gemini-cli":      "google",
		"dialtone-agent":  "dialtone",
		"dialtone-task":   "dialtone",
		"dialtone-node":   "dialtone",
	}
	for app, want := range expected {
		if got := ProviderForApp(app); got != want {
			t.Errorf("ProviderForApp(%q) = %q, want %q", app, got, want)
		}
	}
}
