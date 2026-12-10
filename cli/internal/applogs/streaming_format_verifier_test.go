package applogs

import (
	"bytes"
	"context"
	"encoding/json"
	"io"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"sync"
	"testing"
	"time"
)

var unifiedLogLineRE = regexp.MustCompile(`^\S+ (DEBUG|INFO|WARN|ERROR) [^\s:]+:[^\s:]+:\d+ .+$`)

type firstByteWriter struct {
	mu        sync.Mutex
	buf       bytes.Buffer
	firstOnce sync.Once
	firstAt   time.Time
	firstCh   chan time.Time
}

func newFirstByteWriter() *firstByteWriter {
	return &firstByteWriter{
		firstCh: make(chan time.Time, 1),
	}
}

func (w *firstByteWriter) Write(p []byte) (int, error) {
	w.mu.Lock()
	n, err := w.buf.Write(p)
	w.mu.Unlock()
	if n > 0 {
		now := time.Now()
		w.firstOnce.Do(func() {
			w.mu.Lock()
			w.firstAt = now
			w.mu.Unlock()
			w.firstCh <- now
		})
	}
	return n, err
}

func (w *firstByteWriter) String() string {
	w.mu.Lock()
	defer w.mu.Unlock()
	return w.buf.String()
}

func (w *firstByteWriter) waitFirstByte(t *testing.T, started time.Time, maxWait time.Duration) time.Duration {
	t.Helper()
	select {
	case ts := <-w.firstCh:
		d := ts.Sub(started)
		if d > maxWait {
			t.Fatalf("first streamed byte took %v (limit %v)", d, maxWait)
		}
		return d
	case <-time.After(maxWait):
		t.Fatalf("timed out waiting for first streamed byte after %v (output so far: %q)", maxWait, w.String())
		return maxWait
	}
}

func waitForSubstring(w *firstByteWriter, needle string, maxWait time.Duration) bool {
	deadline := time.Now().Add(maxWait)
	for time.Now().Before(deadline) {
		if strings.Contains(w.String(), needle) {
			return true
		}
		time.Sleep(20 * time.Millisecond)
	}
	return strings.Contains(w.String(), needle)
}

func assertAllLinesUnifiedFormat(t *testing.T, label, raw string) int {
	t.Helper()
	lines := strings.Split(strings.TrimRight(raw, "\r\n"), "\n")
	checked := 0
	for i, line := range lines {
		line = strings.TrimSuffix(line, "\r")
		if strings.TrimSpace(line) == "" {
			continue
		}
		checked++
		if !unifiedLogLineRE.MatchString(line) {
			t.Errorf("%s line %d failed unified log regex: %q", label, i+1, line)
			continue
		}
		fields := strings.SplitN(line, " ", 4)
		if _, err := time.Parse(time.RFC3339, fields[0]); err != nil {
			t.Errorf("%s line %d timestamp %q is not valid RFC3339: %v", label, i+1, fields[0], err)
		}
	}
	if checked == 0 {
		t.Errorf("%s emitted 0 log lines", label)
	}
	return checked
}

func TestVerifier_LogsAppDefaultFollowAndNoFollow(t *testing.T) {
	home := t.TempDir()
	claudeDir := filepath.Join(home, "Library", "Logs", "Claude")
	if err := os.MkdirAll(claudeDir, 0o755); err != nil {
		t.Fatal(err)
	}
	logPath := filepath.Join(claudeDir, "main.log")
	if err := os.WriteFile(logPath, []byte("third-party-initial-line\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	env := Env{GOOS: "darwin", HomeDir: home}

	// 1. Default (no --follow flag) must stream in follow mode with first byte < 1s.
	opts, err := ParseArgs([]string{"claude", "--timeout", "1500ms"})
	if err != nil {
		t.Fatalf("ParseArgs(claude): %v", err)
	}
	if !opts.Follow {
		t.Fatalf("expected dialtone logs <app> to default to follow mode (opts.Follow=true)")
	}

	out := newFirstByteWriter()
	errBuf := newFirstByteWriter()
	started := time.Now()
	done := make(chan int, 1)
	go func() {
		done <- Run(context.Background(), env, opts, out, errBuf)
	}()

	ttfb := out.waitFirstByte(t, started, time.Second)
	t.Logf("METRIC logs_app_ttfb_ms=%d", ttfb.Milliseconds())

	// Append a live line after initial output and verify follow picks it up.
	time.Sleep(120 * time.Millisecond)
	f, err := os.OpenFile(logPath, os.O_APPEND|os.O_WRONLY, 0o644)
	if err != nil {
		t.Fatal(err)
	}
	_, _ = f.WriteString("third-party-live-appended-line\n")
	_ = f.Close()

	if !waitForSubstring(out, "third-party-live-appended-line", time.Second) {
		t.Fatalf("default follow mode did not stream appended line within 1s; got %q", out.String())
	}

	select {
	case code := <-done:
		if code != 0 {
			t.Fatalf("default follow exited %d stderr=%q", code, errBuf.String())
		}
	case <-time.After(3 * time.Second):
		t.Fatalf("dialtone logs claude --timeout 1500ms did not exit cleanly")
	}

	// Third-party lines must NOT be rewritten into dialtone's log prefix.
	for _, wantExact := range []string{"third-party-initial-line", "third-party-live-appended-line"} {
		found := false
		for _, l := range strings.Split(out.String(), "\n") {
			if strings.TrimSpace(l) == wantExact {
				found = true
				break
			}
		}
		if !found {
			t.Fatalf("third-party program output was altered; missing raw line %q in %q", wantExact, out.String())
		}
	}

	// 2. --no-follow must opt out and exit immediately after initial lines.
	nfOpts, err := ParseArgs([]string{"claude", "--no-follow"})
	if err != nil {
		t.Fatalf("ParseArgs(--no-follow): %v", err)
	}
	if nfOpts.Follow {
		t.Fatalf("expected --no-follow to set Follow=false")
	}
	var nfOut, nfErr bytes.Buffer
	nfStart := time.Now()
	if code := Run(context.Background(), env, nfOpts, &nfOut, &nfErr); code != 0 {
		t.Fatalf("--no-follow exited %d stderr=%q", code, nfErr.String())
	}
	if time.Since(nfStart) > time.Second {
		t.Fatalf("--no-follow took too long: %v", time.Since(nfStart))
	}
	if !strings.Contains(nfOut.String(), "third-party-initial-line") {
		t.Fatalf("--no-follow missing initial line: %q", nfOut.String())
	}
}

func TestVerifier_LogsAgentDefaultFollowStreamingAndJSON(t *testing.T) {
	home := t.TempDir()
	agyDir := filepath.Join(home, ".gemini", "antigravity-cli", "log")
	if err := os.MkdirAll(agyDir, 0o755); err != nil {
		t.Fatal(err)
	}
	agyLog := filepath.Join(agyDir, "cli.log")
	now := time.Now().UTC()
	initialLine := now.Add(-2*time.Second).Format(time.RFC3339) + " initial-agent-entry\n"
	if err := os.WriteFile(agyLog, []byte(initialLine), 0o644); err != nil {
		t.Fatal(err)
	}
	env := Env{GOOS: "darwin", HomeDir: home}

	// Slow remote peer (sleeps 2.5s) proves local lines stream IMMEDIATELY without buffering until slow peers finish.
	discover := func(_ context.Context, _ Env, _ Options) ([]MeshNode, string, error) {
		return []MeshNode{
			{Name: "node-local", OS: "darwin", Local: true},
			{Name: "node-slow", OS: "linux", Local: false},
		}, "node-local", nil
	}
	slowExec := func(ctx context.Context, _ string, _ []string, stdout, _ io.Writer) error {
		select {
		case <-time.After(2500 * time.Millisecond):
			_, _ = io.WriteString(stdout, `{"nodes":[{"node":"node-slow","status":"ok"}],"lines":[]}`)
			return nil
		case <-ctx.Done():
			return ctx.Err()
		}
	}

	opts, err := ParseArgs([]string{"agent", "--since", "5m", "--timeout", "1200ms"})
	if err != nil {
		t.Fatalf("ParseArgs(agent): %v", err)
	}
	opts.HostName = "node-local"
	opts.DiscoverNodes = discover
	opts.ExecRunner = slowExec

	out := newFirstByteWriter()
	errBuf := newFirstByteWriter()
	started := time.Now()
	ctx, cancel := context.WithTimeout(context.Background(), 1500*time.Millisecond)
	defer cancel()

	done := make(chan int, 1)
	go func() {
		done <- Run(ctx, env, opts, out, errBuf)
	}()

	ttfb := out.waitFirstByte(t, started, time.Second)
	t.Logf("METRIC logs_agent_ttfb_ms=%d", ttfb.Milliseconds())

	if !waitForSubstring(out, "initial-agent-entry", time.Second) {
		t.Fatalf("logs agent did not stream initial local line before slow peer finished; got %q", out.String())
	}

	// Append a live line while following and confirm it streams immediately.
	time.Sleep(120 * time.Millisecond)
	f, err := os.OpenFile(agyLog, os.O_APPEND|os.O_WRONLY, 0o644)
	if err != nil {
		t.Fatal(err)
	}
	_, _ = f.WriteString(time.Now().UTC().Format(time.RFC3339) + " live-followed-agent-entry\n")
	_ = f.Close()

	if !waitForSubstring(out, "live-followed-agent-entry", time.Second) {
		t.Fatalf("logs agent default follow did not stream live appended line; got %q", out.String())
	}

	<-done
	assertAllLinesUnifiedFormat(t, "logs agent stdout", out.String())

	// --no-follow returns immediately as finite snapshot.
	nfOpts, err := ParseArgs([]string{"agent", "--local", "--since", "5m", "--no-follow"})
	if err != nil {
		t.Fatalf("ParseArgs(agent --no-follow): %v", err)
	}
	var nfOut, nfErr bytes.Buffer
	nfStart := time.Now()
	if code := Run(context.Background(), env, nfOpts, &nfOut, &nfErr); code != 0 {
		t.Fatalf("agent --no-follow exited %d stderr=%q", code, nfErr.String())
	}
	if time.Since(nfStart) > time.Second {
		t.Fatalf("agent --no-follow took %v", time.Since(nfStart))
	}
	assertAllLinesUnifiedFormat(t, "logs agent --no-follow stdout", nfOut.String())

	// --json stays a finite snapshot unless --follow is given.
	jsonOpts, err := ParseArgs([]string{"agent", "--local", "--since", "5m", "--json"})
	if err != nil {
		t.Fatalf("ParseArgs(agent --json): %v", err)
	}
	var jOut, jErr bytes.Buffer
	if code := Run(context.Background(), env, jsonOpts, &jOut, &jErr); code != 0 {
		t.Fatalf("agent --json exited %d stderr=%q", code, jErr.String())
	}
	var rep AgentReport
	if err := json.Unmarshal(jOut.Bytes(), &rep); err != nil {
		t.Fatalf("agent --json must remain valid finite JSON: %v\nraw=%s", err, jOut.String())
	}
}

func TestVerifier_LogsQueryDefaultFollowAndNoFollow(t *testing.T) {
	home := t.TempDir()
	agyDir := filepath.Join(home, ".gemini", "antigravity-cli", "log")
	if err := os.MkdirAll(agyDir, 0o755); err != nil {
		t.Fatal(err)
	}
	agyLog := filepath.Join(agyDir, "cli.log")
	if err := os.WriteFile(agyLog, []byte(time.Now().UTC().Format(time.RFC3339)+" MATCH_KEY first-match\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	env := Env{GOOS: "darwin", HomeDir: home}
	indexDir := filepath.Join(home, ".dialtone", "logs-index")

	opts, err := ParseArgs([]string{"query", "--app", "agy", "--grep", "MATCH_KEY", "--index-dir", indexDir, "--timeout", "1200ms"})
	if err != nil {
		t.Fatalf("ParseArgs(query): %v", err)
	}

	out := newFirstByteWriter()
	errBuf := newFirstByteWriter()
	started := time.Now()
	done := make(chan int, 1)
	go func() {
		done <- Run(context.Background(), env, opts, out, errBuf)
	}()

	ttfb := out.waitFirstByte(t, started, time.Second)
	t.Logf("METRIC logs_query_ttfb_ms=%d", ttfb.Milliseconds())

	if !waitForSubstring(out, "first-match", time.Second) {
		t.Fatalf("logs query did not stream initial match; got %q", out.String())
	}

	time.Sleep(120 * time.Millisecond)
	f, err := os.OpenFile(agyLog, os.O_APPEND|os.O_WRONLY, 0o644)
	if err != nil {
		t.Fatal(err)
	}
	_, _ = f.WriteString(time.Now().UTC().Format(time.RFC3339) + " MATCH_KEY second-live-match\n")
	_ = f.Close()

	if !waitForSubstring(out, "second-live-match", time.Second) {
		t.Fatalf("logs query default follow did not stream live match; got %q", out.String())
	}

	select {
	case code := <-done:
		if code != 0 {
			t.Fatalf("logs query exited %d stderr=%q", code, errBuf.String())
		}
	case <-time.After(3 * time.Second):
		t.Fatalf("logs query did not exit on --timeout")
	}
	assertAllLinesUnifiedFormat(t, "logs query stdout", out.String())

	// --no-follow returns immediately.
	nfOpts, err := ParseArgs([]string{"query", "--app", "agy", "--grep", "MATCH_KEY", "--index-dir", indexDir, "--no-follow"})
	if err != nil {
		t.Fatalf("ParseArgs(query --no-follow): %v", err)
	}
	var nfOut, nfErr bytes.Buffer
	if code := Run(context.Background(), env, nfOpts, &nfOut, &nfErr); code != 0 {
		t.Fatalf("query --no-follow exited %d stderr=%q", code, nfErr.String())
	}
	assertAllLinesUnifiedFormat(t, "logs query --no-follow stdout", nfOut.String())

	// --json remains finite snapshot unless --follow is passed.
	jOpts, err := ParseArgs([]string{"query", "--app", "agy", "--grep", "MATCH_KEY", "--index-dir", indexDir, "--json"})
	if err != nil {
		t.Fatalf("ParseArgs(query --json): %v", err)
	}
	var jOut, jErr bytes.Buffer
	if code := Run(context.Background(), env, jOpts, &jOut, &jErr); code != 0 {
		t.Fatalf("query --json exited %d stderr=%q", code, jErr.String())
	}
	var matches []LogLineMatch
	if err := json.Unmarshal(jOut.Bytes(), &matches); err != nil {
		t.Fatalf("query --json must remain valid finite JSON: %v\nraw=%s", err, jOut.String())
	}
}

func TestVerifier_LogsStoreDefaultFollowAndNoFollow(t *testing.T) {
	home := t.TempDir()
	agyDir := filepath.Join(home, ".gemini", "antigravity-cli", "log")
	if err := os.MkdirAll(agyDir, 0o755); err != nil {
		t.Fatal(err)
	}
	agyLog := filepath.Join(agyDir, "cli.log")
	if err := os.WriteFile(agyLog, []byte(time.Now().UTC().Format(time.RFC3339)+" store-initial-line\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	env := Env{GOOS: "darwin", HomeDir: home}
	indexDir := filepath.Join(home, ".dialtone", "logs-index")

	opts, err := ParseArgs([]string{"store", "--local", "--since", "20m", "--dry-run", "--index-dir", indexDir, "--timeout", "1200ms"})
	if err != nil {
		t.Fatalf("ParseArgs(store): %v", err)
	}
	opts.BlobClient = newFakeBlobStore()

	out := newFirstByteWriter()
	errBuf := newFirstByteWriter()
	started := time.Now()
	done := make(chan int, 1)
	go func() {
		done <- Run(context.Background(), env, opts, out, errBuf)
	}()

	ttfb := out.waitFirstByte(t, started, time.Second)
	t.Logf("METRIC logs_store_ttfb_ms=%d", ttfb.Milliseconds())

	if !waitForSubstring(out, "store-initial-line", time.Second) {
		t.Fatalf("logs store did not stream initial line; got %q", out.String())
	}

	time.Sleep(120 * time.Millisecond)
	f, err := os.OpenFile(agyLog, os.O_APPEND|os.O_WRONLY, 0o644)
	if err != nil {
		t.Fatal(err)
	}
	_, _ = f.WriteString(time.Now().UTC().Format(time.RFC3339) + " store-live-appended-line\n")
	_ = f.Close()

	if !waitForSubstring(out, "store-live-appended-line", time.Second) {
		t.Fatalf("logs store default follow did not stream live appended line; got %q", out.String())
	}

	select {
	case code := <-done:
		if code != 0 {
			t.Fatalf("logs store exited %d stderr=%q", code, errBuf.String())
		}
	case <-time.After(3 * time.Second):
		t.Fatalf("logs store did not exit on --timeout")
	}
	assertAllLinesUnifiedFormat(t, "logs store stdout", out.String())

	// --no-follow returns immediately.
	nfOpts, err := ParseArgs([]string{"store", "--local", "--since", "20m", "--dry-run", "--index-dir", indexDir, "--no-follow"})
	if err != nil {
		t.Fatalf("ParseArgs(store --no-follow): %v", err)
	}
	nfOpts.BlobClient = newFakeBlobStore()
	var nfOut, nfErr bytes.Buffer
	if code := Run(context.Background(), env, nfOpts, &nfOut, &nfErr); code != 0 {
		t.Fatalf("store --no-follow exited %d stderr=%q", code, nfErr.String())
	}
	assertAllLinesUnifiedFormat(t, "logs store --no-follow stdout", nfOut.String())

	// --json stays finite snapshot unless --follow is given.
	jOpts, err := ParseArgs([]string{"store", "--local", "--since", "20m", "--dry-run", "--index-dir", indexDir, "--json"})
	if err != nil {
		t.Fatalf("ParseArgs(store --json): %v", err)
	}
	jOpts.BlobClient = newFakeBlobStore()
	var jOut, jErr bytes.Buffer
	if code := Run(context.Background(), env, jOpts, &jOut, &jErr); code != 0 {
		t.Fatalf("store --json exited %d stderr=%q", code, jErr.String())
	}
	var rep StoreReport
	if err := json.Unmarshal(jOut.Bytes(), &rep); err != nil {
		t.Fatalf("store --json must remain valid finite JSON: %v\nraw=%s", err, jOut.String())
	}
}

func TestVerifier_UnifiedFormatOnDialtoneErrorsAndStatus(t *testing.T) {
	home := t.TempDir()
	env := Env{GOOS: "darwin", HomeDir: home}

	// Unknown app emits dialtone ERROR log line matching unified format.
	var out, errBuf bytes.Buffer
	code := Run(context.Background(), env, Options{App: "nonexistent-app-xyz", Lines: 10}, &out, &errBuf)
	if code == 0 {
		t.Fatalf("expected non-zero exit for unknown app")
	}
	assertAllLinesUnifiedFormat(t, "unknown app stderr", errBuf.String())

	// Not-installed app emits dialtone INFO log line matching unified format.
	out.Reset()
	errBuf.Reset()
	code = Run(context.Background(), env, Options{App: "chatgpt", Lines: 10}, &out, &errBuf)
	if code != 0 {
		t.Fatalf("expected exit 0 for not-installed app, got %d", code)
	}
	assertAllLinesUnifiedFormat(t, "not-installed stdout", out.String())
}
