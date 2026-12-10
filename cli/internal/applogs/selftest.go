package applogs

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"regexp"
	"runtime"
	"strings"
	"time"

	"github.com/timcash/dialtone/cli/internal/logfmt"
)

const pluginTestSchema = "dialtone.plugin.test.v1"

// SelfTestOptions configures `dialtone logs test` and `dialtone logs doctor`.
type SelfTestOptions struct {
	JSON    bool
	Offline bool
	APIURL  string
}

type pluginTestReport struct {
	Schema     string             `json:"schema"`
	Plugin     string             `json:"plugin"`
	Version    string             `json:"version"`
	Digest     string             `json:"digest,omitempty"`
	Node       string             `json:"node,omitempty"`
	OS         string             `json:"os"`
	Arch       string             `json:"arch"`
	OK         bool               `json:"ok"`
	DurationMS int64              `json:"duration_ms"`
	Summary    pluginTestSummary  `json:"summary"`
	Metrics    *pluginTestMetrics `json:"metrics,omitempty"`
	Checks     []pluginTestCheck  `json:"checks"`
}

type pluginTestMetrics struct {
	FirstByteMS         int64   `json:"first_byte_ms"`
	FormatCompliancePct float64 `json:"format_compliance_pct"`
}

type pluginTestSummary struct {
	Pass int `json:"pass"`
	Fail int `json:"fail"`
	Skip int `json:"skip"`
}

type pluginTestCheck struct {
	ID         string `json:"id"`
	Name       string `json:"name"`
	Status     string `json:"status"` // pass | fail | skip
	DurationMS int64  `json:"duration_ms"`
	Detail     string `json:"detail"`
	Error      string `json:"error,omitempty"`
}

func parseSelfTestArgs(cmd string, args []string) (Options, error) {
	opts := Options{
		Command: cmd,
		SelfTest: SelfTestOptions{
			APIURL: strings.TrimSpace(os.Getenv("DIALTONE_API")),
		},
	}
	for i := 0; i < len(args); i++ {
		arg := args[i]
		switch {
		case arg == "-h" || arg == "--help" || arg == "help":
			opts.Help = true
		case arg == "--json":
			opts.SelfTest.JSON = true
		case arg == "--offline":
			opts.SelfTest.Offline = true
		case arg == "--api":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --api requires a value")
			}
			i++
			opts.SelfTest.APIURL = strings.TrimSpace(args[i])
		case strings.HasPrefix(arg, "--api="):
			opts.SelfTest.APIURL = strings.TrimSpace(strings.TrimPrefix(arg, "--api="))
		default:
			return opts, fmt.Errorf("unknown %s argument %q", cmd, arg)
		}
	}
	return opts, nil
}

func leakedSecretEnvVars(environ []string) []string {
	forbiddenExact := map[string]bool{
		"DIALTONE_SECRET":        true,
		"DIALTONE_SECRET_KEY":    true,
		"DIALTONE_GATEWAY_TOKEN": true,
		"MESH_ORIGIN_TOKEN":      true,
		"CLOUDFLARE_API_TOKEN":   true,
		"GITHUB_TOKEN":           true,
		"OPENAI_API_KEY":         true,
		"ANTHROPIC_API_KEY":      true,
	}
	var leaked []string
	for _, entry := range environ {
		k, v, ok := strings.Cut(entry, "=")
		if !ok || strings.TrimSpace(v) == "" {
			continue
		}
		upper := strings.ToUpper(strings.TrimSpace(k))
		if forbiddenExact[upper] || strings.HasPrefix(upper, "DIALTONE_SECRET") {
			leaked = append(leaked, k)
		}
	}
	return leaked
}

func checkDaemonPluginVerified(apiURL, pluginName string) (verified bool, digest string, detail string, err error) {
	base := strings.TrimSpace(apiURL)
	if base == "" {
		base = "http://127.0.0.1:8788"
	}
	base = strings.TrimRight(base, "/")
	client := &http.Client{Timeout: 2 * time.Second}
	resp, err := client.Get(base + "/api/plugins")
	if err != nil {
		return false, "", "", fmt.Errorf("GET %s/api/plugins: %w", base, err)
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return false, "", "", fmt.Errorf("GET %s/api/plugins returned HTTP %d", base, resp.StatusCode)
	}
	var payload struct {
		Plugins []struct {
			Verified bool `json:"verified"`
			Manifest struct {
				Name       string `json:"name"`
				BlobDigest string `json:"blob_digest"`
			} `json:"manifest"`
		} `json:"plugins"`
	}
	if err := json.NewDecoder(io.LimitReader(resp.Body, 2<<20)).Decode(&payload); err != nil {
		return false, "", "", fmt.Errorf("decode /api/plugins: %w", err)
	}
	for _, p := range payload.Plugins {
		if p.Manifest.Name == pluginName {
			if p.Verified {
				return true, p.Manifest.BlobDigest, fmt.Sprintf("verified=true digest=%s", p.Manifest.BlobDigest), nil
			}
			return false, p.Manifest.BlobDigest, "", fmt.Errorf("plugin %q is installed but verified=false", pluginName)
		}
	}
	return false, "", "", fmt.Errorf("plugin %q not listed in %s/api/plugins", pluginName, base)
}

func runSelfTest(ctx context.Context, opts Options, stdout, stderr io.Writer) int {
	started := time.Now()
	node := strings.TrimSpace(os.Getenv("DIALTONE_NODE"))
	if node == "" {
		node, _ = os.Hostname()
	}
	report := pluginTestReport{
		Schema:  pluginTestSchema,
		Plugin:  "logs",
		Version: "0.6.4",
		Node:    node,
		OS:      runtime.GOOS,
		Arch:    runtime.GOARCH,
	}
	preconditionFailed := false

	// 01: Env isolation & zero leaked secrets
	t0 := time.Now()
	leaked := leakedSecretEnvVars(os.Environ())
	if len(leaked) > 0 {
		report.Checks = append(report.Checks, pluginTestCheck{
			ID:         "01-env-isolation",
			Name:       "Plugin env and zero leaked secrets",
			Status:     "fail",
			DurationMS: time.Since(t0).Milliseconds(),
			Detail:     fmt.Sprintf("%d forbidden secret env var(s) present", len(leaked)),
			Error:      "leaked env vars: " + strings.Join(leaked, ", "),
		})
	} else {
		pName := os.Getenv("DIALTONE_PLUGIN_NAME")
		if pName == "" {
			pName = "standalone"
		}
		report.Checks = append(report.Checks, pluginTestCheck{
			ID:         "01-env-isolation",
			Name:       "Plugin env and zero leaked secrets",
			Status:     "pass",
			DurationMS: time.Since(t0).Milliseconds(),
			Detail:     fmt.Sprintf("plugin=%s, 0 secret env vars leaked", pName),
		})
	}

	// 02: Loopback /api/plugins verification
	t1 := time.Now()
	if opts.SelfTest.Offline {
		report.Checks = append(report.Checks, pluginTestCheck{
			ID:         "02-daemon-verified",
			Name:       "Loopback /api/plugins verified=true",
			Status:     "skip",
			DurationMS: time.Since(t1).Milliseconds(),
			Detail:     "skipped (--offline)",
		})
	} else {
		ok, dig, detail, err := checkDaemonPluginVerified(opts.SelfTest.APIURL, "logs")
		if err != nil || !ok {
			preconditionFailed = true
			errMsg := ""
			if err != nil {
				errMsg = err.Error()
			}
			report.Checks = append(report.Checks, pluginTestCheck{
				ID:         "02-daemon-verified",
				Name:       "Loopback /api/plugins verified=true",
				Status:     "fail",
				DurationMS: time.Since(t1).Milliseconds(),
				Detail:     "daemon verification check failed",
				Error:      errMsg,
			})
		} else {
			report.Digest = dig
			report.Checks = append(report.Checks, pluginTestCheck{
				ID:         "02-daemon-verified",
				Name:       "Loopback /api/plugins verified=true",
				Status:     "pass",
				DurationMS: time.Since(t1).Milliseconds(),
				Detail:     detail,
			})
		}
	}

	// 03: Deterministic secret redaction fixture
	t2 := time.Now()
	sample := "Authorization: Bearer sk-ant-api03-secret1234567890abcdef api_key=supersecretval123"
	redacted := RedactText(sample)
	if strings.Contains(redacted, "secret1234567890abcdef") || strings.Contains(redacted, "supersecretval123") {
		report.Checks = append(report.Checks, pluginTestCheck{
			ID:         "03-redact-fixture",
			Name:       "Secret redaction filter",
			Status:     "fail",
			DurationMS: time.Since(t2).Milliseconds(),
			Detail:     "raw secret survived RedactText",
			Error:      "redaction filter leaked test secret",
		})
	} else {
		report.Checks = append(report.Checks, pluginTestCheck{
			ID:         "03-redact-fixture",
			Name:       "Secret redaction filter",
			Status:     "pass",
			DurationMS: time.Since(t2).Milliseconds(),
			Detail:     "bearer token and api_key redacted cleanly",
		})
	}

	// 04: Hermetic temp-dir dry-run capture + JSONL index query round-trip
	t3 := time.Now()
	if err := runHermeticLogsFixture(ctx); err != nil {
		report.Checks = append(report.Checks, pluginTestCheck{
			ID:         "04-domain-fixture",
			Name:       "Temp-dir dry-run capture and index round-trip",
			Status:     "fail",
			DurationMS: time.Since(t3).Milliseconds(),
			Detail:     "domain fixture failed",
			Error:      err.Error(),
		})
	} else {
		report.Checks = append(report.Checks, pluginTestCheck{
			ID:         "04-domain-fixture",
			Name:       "Temp-dir dry-run capture and index round-trip",
			Status:     "pass",
			DurationMS: time.Since(t3).Milliseconds(),
			Detail:     "dry-run capture and JSONL index query passed in temp dir",
		})
	}

	// 05: Default streaming follow mode (<1s first byte) & --no-follow opt-out
	t4 := time.Now()
	firstByteMS, streamErr := runHermeticStreamingCheck(ctx)
	if streamErr != nil {
		report.Checks = append(report.Checks, pluginTestCheck{
			ID:         "05-streaming-follow",
			Name:       "Default follow streaming (<1s first byte) and --no-follow",
			Status:     "fail",
			DurationMS: time.Since(t4).Milliseconds(),
			Detail:     "streaming check failed",
			Error:      streamErr.Error(),
		})
	} else {
		report.Checks = append(report.Checks, pluginTestCheck{
			ID:         "05-streaming-follow",
			Name:       "Default follow streaming (<1s first byte) and --no-follow",
			Status:     "pass",
			DurationMS: time.Since(t4).Milliseconds(),
			Detail:     fmt.Sprintf("default follow streamed first byte in %dms and honored --no-follow", firstByteMS),
		})
	}

	// 06: Unified log format compliance (100% regex match)
	t5 := time.Now()
	fmtPct, fmtErr := runHermeticLogFormatCheck()
	if fmtErr != nil {
		report.Checks = append(report.Checks, pluginTestCheck{
			ID:         "06-unified-log-format",
			Name:       "Unified RFC3339 file:fn:line log format",
			Status:     "fail",
			DurationMS: time.Since(t5).Milliseconds(),
			Detail:     fmt.Sprintf("%.1f%% compliant", fmtPct),
			Error:      fmtErr.Error(),
		})
	} else {
		report.Checks = append(report.Checks, pluginTestCheck{
			ID:         "06-unified-log-format",
			Name:       "Unified RFC3339 file:fn:line log format",
			Status:     "pass",
			DurationMS: time.Since(t5).Milliseconds(),
			Detail:     fmt.Sprintf("%.1f%% of emitted dialtone log lines match unified format", fmtPct),
		})
	}
	report.Metrics = &pluginTestMetrics{
		FirstByteMS:         firstByteMS,
		FormatCompliancePct: fmtPct,
	}

	for _, c := range report.Checks {
		switch c.Status {
		case "pass":
			report.Summary.Pass++
		case "fail":
			report.Summary.Fail++
		case "skip":
			report.Summary.Skip++
		}
	}
	report.OK = report.Summary.Fail == 0
	report.DurationMS = time.Since(started).Milliseconds()

	if opts.SelfTest.JSON {
		enc := json.NewEncoder(stdout)
		enc.SetIndent("", "  ")
		_ = enc.Encode(report)
	} else {
		// 05: Default streaming follow mode (<1s first byte) & --no-follow opt-out
	t4 := time.Now()
	firstByteMS, streamErr := runHermeticStreamingCheck(ctx)
	if streamErr != nil {
		report.Checks = append(report.Checks, pluginTestCheck{
			ID:         "05-streaming-follow",
			Name:       "Default follow streaming (<1s first byte) and --no-follow",
			Status:     "fail",
			DurationMS: time.Since(t4).Milliseconds(),
			Detail:     "streaming check failed",
			Error:      streamErr.Error(),
		})
	} else {
		report.Checks = append(report.Checks, pluginTestCheck{
			ID:         "05-streaming-follow",
			Name:       "Default follow streaming (<1s first byte) and --no-follow",
			Status:     "pass",
			DurationMS: time.Since(t4).Milliseconds(),
			Detail:     fmt.Sprintf("default follow streamed first byte in %dms and honored --no-follow", firstByteMS),
		})
	}

	// 06: Unified log format compliance (100% regex match)
	t5 := time.Now()
	fmtPct, fmtErr := runHermeticLogFormatCheck()
	if fmtErr != nil {
		report.Checks = append(report.Checks, pluginTestCheck{
			ID:         "06-unified-log-format",
			Name:       "Unified RFC3339 file:fn:line log format",
			Status:     "fail",
			DurationMS: time.Since(t5).Milliseconds(),
			Detail:     fmt.Sprintf("%.1f%% compliant", fmtPct),
			Error:      fmtErr.Error(),
		})
	} else {
		report.Checks = append(report.Checks, pluginTestCheck{
			ID:         "06-unified-log-format",
			Name:       "Unified RFC3339 file:fn:line log format",
			Status:     "pass",
			DurationMS: time.Since(t5).Milliseconds(),
			Detail:     fmt.Sprintf("%.1f%% of emitted dialtone log lines match unified format", fmtPct),
		})
	}
	report.Metrics = &pluginTestMetrics{
		FirstByteMS:         firstByteMS,
		FormatCompliancePct: fmtPct,
	}

	for _, c := range report.Checks {
			_, _ = fmt.Fprintf(stdout, "[%s] %s: %s (%s)\n", strings.ToUpper(c.Status), c.ID, c.Name, c.Detail)
			if c.Error != "" {
				_, _ = fmt.Fprintf(stderr, "  error: %s\n", c.Error)
			}
		}
		_, _ = fmt.Fprintf(stdout, "summary: pass=%d fail=%d skip=%d (%dms)\n", report.Summary.Pass, report.Summary.Fail, report.Summary.Skip, report.DurationMS)
	}

	if report.OK {
		return 0
	}
	// If only the daemon precondition failed while env/domain checks passed, return 3.
	if preconditionFailed && report.Summary.Fail == 1 {
		return 3
	}
	return 1
}

func runHermeticLogsFixture(ctx context.Context) error {
	tmp, err := os.MkdirTemp("", "dialtone-logs-selftest-*")
	if err != nil {
		return err
	}
	defer os.RemoveAll(tmp)

	logDir := filepath.Join(tmp, "Library", "Logs", "Claude")
	if err := os.MkdirAll(logDir, 0o755); err != nil {
		return err
	}
	logFile := filepath.Join(logDir, "main.log")
	if err := os.WriteFile(logFile, []byte("[2026-12-07 12:00:00] model=claude-sonnet-4-6 Bearer sk-test-should-redact-999999\n"), 0o644); err != nil {
		return err
	}
	env := Env{GOOS: "darwin", HomeDir: tmp}
	indexDir := filepath.Join(tmp, ".dialtone", "logs-index")

	capOpts, err := ParseArgs([]string{"capture", "--apps", "claude", "--dry-run", "--index-dir", indexDir, "--host", "selftest-node"})
	if err != nil {
		return err
	}
	var out, errBuf bytes.Buffer
	if code := Run(ctx, env, capOpts, &out, &errBuf); code != 0 {
		return fmt.Errorf("dry-run capture exited %d: %s", code, errBuf.String())
	}
	if strings.Contains(out.String(), "should-redact-999999") {
		return fmt.Errorf("dry-run capture output leaked secret")
	}

	store := NewIndexStore(indexDir)
	rec := ChunkRecord{
		SHA256:        strings.Repeat("a", 64),
		Host:          "selftest-node",
		App:           "claude",
		Provider:      "anthropic",
		Model:         "claude-sonnet-4-6",
		CapturedAt:    "2026-12-07T12:00:00Z",
		LastTimestamp: "2026-12-07T12:00:00Z",
		LineCount:     1,
		ByteSize:      64,
	}
	if _, _, _, err := store.Merge(rec); err != nil {
		return fmt.Errorf("merge index record: %w", err)
	}
	loaded, err := store.Load()
	if err != nil || len(loaded) != 1 || loaded[0].App != "claude" {
		return fmt.Errorf("index round-trip failed: len=%d err=%v", len(loaded), err)
	}
	return nil
}

var selftestUnifiedRE = regexp.MustCompile(`^\S+ (DEBUG|INFO|WARN|ERROR) [^\s:]+:[^\s:]+:\d+ .+$`)

func runHermeticStreamingCheck(ctx context.Context) (int64, error) {
	tmp, err := os.MkdirTemp("", "dialtone-logs-stream-selftest-*")
	if err != nil {
		return 0, err
	}
	defer os.RemoveAll(tmp)

	logDir := filepath.Join(tmp, "Library", "Logs", "Claude")
	if err := os.MkdirAll(logDir, 0o755); err != nil {
		return 0, err
	}
	logFile := filepath.Join(logDir, "main.log")
	if err := os.WriteFile(logFile, []byte("selftest-initial-line\n"), 0o644); err != nil {
		return 0, err
	}
	env := Env{GOOS: "darwin", HomeDir: tmp}

	opts, err := ParseArgs([]string{"claude", "--timeout", "1s"})
	if err != nil {
		return 0, err
	}
	if !opts.Follow {
		return 0, fmt.Errorf("expected default follow mode for logs <app>")
	}
	runCtx, cancel := context.WithCancel(ctx)
	defer cancel()
	started := time.Now()
	var firstMS int64 = -1
	var out, errBuf bytes.Buffer
	firstWriter := &firstByteHookWriter{
		dst: &out,
		onFirst: func() {
			firstMS = time.Since(started).Milliseconds()
			cancel()
		},
	}
	if code := Run(runCtx, env, opts, firstWriter, &errBuf); code != 0 {
		return 0, fmt.Errorf("default follow exited %d: %s", code, errBuf.String())
	}
	if firstMS < 0 {
		return time.Since(started).Milliseconds(), fmt.Errorf("no streamed bytes received")
	}
	if !strings.Contains(out.String(), "selftest-initial-line") {
		return firstMS, fmt.Errorf("missing initial line in streamed output")
	}

	nfOpts, err := ParseArgs([]string{"claude", "--no-follow"})
	if err != nil || nfOpts.Follow {
		return firstMS, fmt.Errorf("--no-follow failed to disable follow")
	}
	out.Reset()
	errBuf.Reset()
	if code := Run(ctx, env, nfOpts, &out, &errBuf); code != 0 {
		return firstMS, fmt.Errorf("--no-follow exited %d: %s", code, errBuf.String())
	}
	return firstMS, nil
}

type firstByteHookWriter struct {
	dst     io.Writer
	fired   bool
	onFirst func()
}

func (w *firstByteHookWriter) Write(p []byte) (int, error) {
	n, err := w.dst.Write(p)
	if n > 0 && !w.fired {
		w.fired = true
		if w.onFirst != nil {
			w.onFirst()
		}
	}
	return n, err
}

func runHermeticLogFormatCheck() (float64, error) {
	var buf bytes.Buffer
	logfmt.Debug(&buf, "selftest debug")
	logfmt.Info(&buf, "selftest info")
	logfmt.Warn(&buf, "selftest warn")
	logfmt.Error(&buf, "selftest error")

	lines := strings.Split(strings.TrimSpace(buf.String()), "\n")
	if len(lines) == 0 {
		return 0, fmt.Errorf("no lines emitted")
	}
	matched := 0
	for _, line := range lines {
		if selftestUnifiedRE.MatchString(line) {
			matched++
		}
	}
	pct := float64(matched) * 100.0 / float64(len(lines))
	if matched != len(lines) {
		return pct, fmt.Errorf("%d/%d lines matched unified regex", matched, len(lines))
	}
	return pct, nil
}

func runDoctor(env Env, opts Options, stdout, stderr io.Writer) int {
	apiURL := opts.SelfTest.APIURL
	if apiURL == "" {
		apiURL = "http://127.0.0.1:8788"
	}
	verified, digest, _, daemonErr := checkDaemonPluginVerified(apiURL, "logs")
	leaked := leakedSecretEnvVars(os.Environ())
	appNames := ValidAppNames()
	foundApps := 0
	for _, name := range appNames {
		spec, ok := ResolveApp(name)
		if !ok {
			continue
		}
		if f, _ := FindNewestLog(env, spec); f != "" {
			foundApps++
		}
	}
	idxDir := DefaultIndexDir(env)
	recs, _ := NewIndexStore(idxDir).Load()

	report := map[string]any{
		"plugin":             "logs",
		"os":                 runtime.GOOS,
		"arch":               runtime.GOARCH,
		"api_url":            apiURL,
		"plugin_verified":    verified,
		"plugin_digest":      digest,
		"leaked_secret_vars": leaked,
		"apps_supported":     len(appNames),
		"apps_with_logs":     foundApps,
		"index_dir":          idxDir,
		"indexed_chunks":     len(recs),
		"ok":                 verified && len(leaked) == 0,
	}
	if daemonErr != nil {
		report["daemon_error"] = daemonErr.Error()
	}

	if opts.SelfTest.JSON {
		enc := json.NewEncoder(stdout)
		enc.SetIndent("", "  ")
		_ = enc.Encode(report)
	} else {
		_, _ = fmt.Fprintf(stdout, "plugin:         logs (%s/%s)\n", runtime.GOOS, runtime.GOARCH)
		_, _ = fmt.Fprintf(stdout, "daemon:         %s (verified=%v)\n", apiURL, verified)
		if digest != "" {
			_, _ = fmt.Fprintf(stdout, "digest:         %s\n", digest)
		}
		if daemonErr != nil {
			_, _ = fmt.Fprintf(stderr, "daemon_error:   %v\n", daemonErr)
		}
		_, _ = fmt.Fprintf(stdout, "secret_leaks:   %d\n", len(leaked))
		_, _ = fmt.Fprintf(stdout, "apps_detected:  %d/%d\n", foundApps, len(appNames))
		_, _ = fmt.Fprintf(stdout, "indexed_chunks: %d (%s)\n", len(recs), idxDir)
	}
	if len(leaked) > 0 {
		return 1
	}
	if !verified {
		return 3
	}
	return 0
}
