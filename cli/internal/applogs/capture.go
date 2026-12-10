package applogs

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strings"
	"time"

	"github.com/timcash/dialtone/cli/internal/logfmt"
)

// DefaultCaptureLines is the default number of lines captured per app by `dialtone logs capture`.
const DefaultCaptureLines = 200

// CaptureOptions holds parsed arguments for `dialtone logs capture`.
type CaptureOptions struct {
	Apps   string
	Lines  int
	DryRun bool
	Every  time.Duration
	JSON   bool
}

// FetchOptions holds parsed arguments for `dialtone logs fetch`.
type FetchOptions struct {
	Target string
}

// IndexOptions holds parsed arguments for `dialtone logs index`.
type IndexOptions struct {
	Action string // "publish", "import", "sync"
	Ticket string
	Node   string
	JSON   bool
}

type captureCycleReport struct {
	Host           string        `json:"host"`
	CapturedAt     string        `json:"captured_at"`
	DryRun         bool          `json:"dry_run"`
	Captured       []ChunkRecord `json:"captured"`
	Skipped        []string      `json:"skipped"`
	Added          int           `json:"added"`
	Deduplicated   int           `json:"deduplicated"`
	IndexTotal     int           `json:"index_total"`
	ManifestTicket string        `json:"manifest_ticket,omitempty"`
}

func resolveCaptureApps(raw string) ([]*AppSpec, error) {
	trimmed := strings.TrimSpace(raw)
	if trimmed == "" || strings.EqualFold(trimmed, "all") {
		out := make([]*AppSpec, 0, len(Apps))
		for i := range Apps {
			out = append(out, &Apps[i])
		}
		return out, nil
	}
	seen := map[string]bool{}
	var out []*AppSpec
	for _, part := range strings.Split(trimmed, ",") {
		name := strings.TrimSpace(part)
		if name == "" {
			continue
		}
		spec, ok := ResolveApp(name)
		if !ok {
			return nil, fmt.Errorf("unknown app %q in --apps (valid: all, %s)", name, strings.Join(ValidAppNames(), ", "))
		}
		if !seen[spec.Name] {
			seen[spec.Name] = true
			out = append(out, spec)
		}
	}
	if len(out) == 0 {
		return nil, fmt.Errorf("--apps did not specify any valid apps")
	}
	return out, nil
}

func resolveStore(env Env, opts Options) *IndexStore {
	dir := strings.TrimSpace(opts.IndexDir)
	if dir == "" {
		dir = DefaultIndexDir(env)
	}
	return NewIndexStore(dir)
}

func resolveBlobClient(env Env, opts Options) BlobClient {
	if opts.BlobClient != nil {
		return opts.BlobClient
	}
	return NewCLIBlobClient(env, opts.DialtoneBin, opts.ExecRunner)
}

func resolveNow(opts Options) time.Time {
	if opts.NowFunc != nil {
		return opts.NowFunc().UTC()
	}
	return time.Now().UTC()
}

func resolveHost(env Env, opts Options) string {
	if h := strings.TrimSpace(opts.HostName); h != "" {
		return h
	}
	return ResolveHostName(env)
}

func runCapture(ctx context.Context, env Env, opts Options, stdout, stderr io.Writer) int {
	specs, err := resolveCaptureApps(opts.Capture.Apps)
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "dialtone logs capture: %v\n", err)
		return 2
	}
	lines := opts.Capture.Lines
	if lines <= 0 {
		lines = DefaultCaptureLines
	}

	if opts.Capture.Every <= 0 {
		if err := runCaptureOnce(ctx, env, opts, specs, lines, stdout, stderr); err != nil {
			_, _ = fmt.Fprintf(stderr, "dialtone logs capture: %v\n", err)
			return 1
		}
		return 0
	}

	// Loop mode (--every <duration>)
	if err := runCaptureOnce(ctx, env, opts, specs, lines, stdout, stderr); err != nil {
		_, _ = fmt.Fprintf(stderr, "dialtone logs capture: cycle failed: %v\n", err)
	}

	ticker := time.NewTicker(opts.Capture.Every)
	defer ticker.Stop()

	for {
		select {
		case <-ctx.Done():
			return 0
		case <-ticker.C:
			if err := runCaptureOnce(ctx, env, opts, specs, lines, stdout, stderr); err != nil {
				_, _ = fmt.Fprintf(stderr, "dialtone logs capture: cycle failed: %v\n", err)
			}
		}
	}
}

func runCaptureOnce(ctx context.Context, env Env, opts Options, specs []*AppSpec, n int, stdout, stderr io.Writer) error {
	now := resolveNow(opts)
	host := resolveHost(env, opts)
	store := resolveStore(env, opts)
	blobClient := resolveBlobClient(env, opts)

	report := captureCycleReport{
		Host:       host,
		CapturedAt: now.UTC().Format(time.RFC3339),
		DryRun:     opts.Capture.DryRun,
		Captured:   []ChunkRecord{},
		Skipped:    []string{},
	}

	var firstErr error
	for _, spec := range specs {
		if ctx.Err() != nil {
			return ctx.Err()
		}
		rec, skipReason, err := captureOneApp(ctx, env, store, blobClient, host, spec, n, opts.Capture.DryRun, now)
		if err != nil {
			_, _ = fmt.Fprintf(stderr, "dialtone logs capture: %s: %v\n", spec.Name, err)
			if firstErr == nil {
				firstErr = fmt.Errorf("%s: %w", spec.Name, err)
			}
			continue
		}
		if skipReason != "" {
			report.Skipped = append(report.Skipped, fmt.Sprintf("%s (%s)", spec.Name, skipReason))
			if !opts.Capture.JSON {
				_, _ = fmt.Fprintf(stdout, "skip %-15s %s\n", spec.Name, skipReason)
			}
			continue
		}
		report.Captured = append(report.Captured, *rec)
		if !opts.Capture.JSON {
			modeTag := "captured"
			if opts.Capture.DryRun {
				modeTag = "dry-run "
			}
			_, _ = fmt.Fprintf(stdout, "%s %-15s provider=%-9s model=%-22s lines=%-4d bytes=%-7d sha256=%s ticket=%s\n",
				modeTag, rec.App, rec.Provider, rec.Model, rec.LineCount, rec.ByteSize, shortSHA(rec.SHA256), rec.BlobTicket)
		}
	}

	if !opts.Capture.DryRun && len(report.Captured) > 0 {
		added, skipped, total, err := store.Merge(report.Captured...)
		if err != nil {
			return fmt.Errorf("update local index: %w", err)
		}
		report.Added = added
		report.Deduplicated = skipped
		report.IndexTotal = total

		manifestPath, _, err := store.WriteManifest(host, now)
		if err != nil {
			return fmt.Errorf("write index manifest: %w", err)
		}
		shareRes, err := blobClient.Share(ctx, manifestPath)
		if err != nil {
			return fmt.Errorf("share index manifest blob: %w", err)
		}
		report.ManifestTicket = shareRes.TicketURI
		if err := store.SaveManifestTicket(shareRes.TicketURI); err != nil {
			return fmt.Errorf("save manifest ticket: %w", err)
		}
		if !opts.Capture.JSON {
			_, _ = fmt.Fprintf(stdout, "index updated: added=%d deduped=%d total=%d\n", added, skipped, total)
			_, _ = fmt.Fprintf(stdout, "manifest ticket: %s\n", shareRes.TicketURI)
		}
	}

	if opts.Capture.JSON {
		enc := json.NewEncoder(stdout)
		enc.SetIndent("", "  ")
		if err := enc.Encode(report); err != nil {
			return err
		}
	}
	return firstErr
}

func captureOneApp(
	ctx context.Context,
	env Env,
	store *IndexStore,
	blobClient BlobClient,
	host string,
	spec *AppSpec,
	n int,
	dryRun bool,
	now time.Time,
) (*ChunkRecord, string, error) {
	target, err := FindNewestLog(env, spec)
	if err != nil {
		return nil, "", err
	}
	if target == "" {
		return nil, "no log found", nil
	}
	if !IsPathSafe(target) {
		return nil, "refused by never-read policy", nil
	}

	refTime := now
	if info, statErr := os.Stat(target); statErr == nil {
		refTime = info.ModTime()
	}

	var (
		rawForModel   []string
		redactedLines []string
	)
	redactor := NewLineRedactor()

	if spec.Format == FormatClaudeJSONL && strings.EqualFold(fileExt(target), ".jsonl") {
		fetch := n + 10
		if fetch < n*2 {
			fetch = n * 2
		}
		rawLines, err := TailLines(target, fetch)
		if err != nil {
			return nil, "", fmt.Errorf("tail %s: %w", filepath.Base(target), err)
		}
		rawForModel = rawLines
		for _, raw := range rawLines {
			if summary, ok := FormatClaudeJSONLLine(raw); ok {
				if clean, emit := redactor.RedactLine(summary); emit {
					redactedLines = append(redactedLines, clean)
				}
			}
		}
		if len(redactedLines) > n {
			redactedLines = redactedLines[len(redactedLines)-n:]
		}
	} else {
		rawLines, err := TailLines(target, n)
		if err != nil {
			return nil, "", fmt.Errorf("tail %s: %w", filepath.Base(target), err)
		}
		for _, raw := range rawLines {
			if clean, emit := redactor.RedactLine(raw); emit {
				redactedLines = append(redactedLines, clean)
			}
		}
	}

	if len(redactedLines) == 0 {
		return nil, "empty log", nil
	}

	// Build redacted chunk content before anything is written to disk or shared.
	chunkContent := []byte(strings.Join(redactedLines, "\n") + "\n")
	sum := sha256.Sum256(chunkContent)
	shaHex := hex.EncodeToString(sum[:])

	firstTS, lastTS := ExtractTimestamps(redactedLines, refTime)
	model := ExtractModel(rawForModel, redactedLines)

	runID := ""
	if spec.Name == "dialtone-agent" {
		runID = ExtractAgentRunID(target)
	}

	rec := &ChunkRecord{
		Host:           host,
		App:            spec.Name,
		Provider:       ProviderForApp(spec.Name),
		Model:          model,
		FirstTimestamp: firstTS,
		LastTimestamp:  lastTS,
		LineCount:      len(redactedLines),
		ByteSize:       int64(len(chunkContent)),
		SHA256:         shaHex,
		CapturedAt:     now.UTC().Format(time.RFC3339),
		SourceFile:     filepath.Base(target),
		RunID:          runID,
	}

	if dryRun {
		rec.BlobTicket = "(dry-run)"
		return rec, "", nil
	}

	chunksDir := store.ChunksDir()
	if err := os.MkdirAll(chunksDir, 0o755); err != nil {
		return nil, "", fmt.Errorf("create chunks dir: %w", err)
	}
	chunkName := fmt.Sprintf("%s-%s-%s.log", sanitizeFileToken(host), sanitizeFileToken(spec.Name), shortSHA(shaHex))
	chunkPath := filepath.Join(chunksDir, chunkName)
	if err := atomicWriteFile(chunkPath, chunkContent, 0o600); err != nil {
		return nil, "", fmt.Errorf("write chunk file: %w", err)
	}

	shareRes, err := blobClient.Share(ctx, chunkPath)
	if err != nil {
		return nil, "", err
	}
	rec.ChunkFile = chunkPath
	rec.BlobTicket = shareRes.TicketURI
	rec.BlobHash = shareRes.Blake3Hash
	return rec, "", nil
}

func runQuery(ctx context.Context, env Env, opts Options, stdout, stderr io.Writer) int {
	localHost := resolveHost(env, opts)
	if node := strings.TrimSpace(opts.Query.Node); node != "" {
		if !strings.EqualFold(node, "local") && !strings.EqualFold(node, "self") && !strings.EqualFold(node, localHost) {
			return runRemoteQuery(ctx, env, opts, stdout, stderr)
		}
		if strings.TrimSpace(opts.Query.Host) == "" {
			opts.Query.Host = localHost
		}
	}

	store := resolveStore(env, opts)

	// Line-level content search (--grep / --regex) reads live log files on disk plus any
	// locally cached index chunk files, applying redaction before matching.
	if isLineQuery(opts.Query) {
		matches, err := QueryLines(env, opts, store)
		if err != nil {
			logfmt.Error(stderr, "dialtone logs query: %v", err)
			return 2
		}
		if matches == nil {
			matches = []LogLineMatch{}
		}
		if opts.Query.JSON && !opts.Query.Follow {
			enc := json.NewEncoder(stdout)
			enc.SetIndent("", "  ")
			if err := enc.Encode(matches); err != nil {
				logfmt.Error(stderr, "dialtone logs query: encode json: %v", err)
				return 1
			}
			return 0
		}
		seen := map[string]bool{}
		emitLine := func(m LogLineMatch) {
			k := fmt.Sprintf("%s|%s|%s|%d|%s|%s", m.Node, m.App, m.File, m.LineNumber, m.Timestamp, m.Text)
			if seen[k] {
				return
			}
			seen[k] = true
			if opts.Query.JSON {
				if b, err := json.Marshal(m); err == nil {
					_, _ = stdout.Write(append(b, '\n'))
				}
			} else {
				logfmt.Info(stdout, "[%s/%s] %s (%s) %s", m.Node, m.App, m.Timestamp, m.File, m.Text)
			}
		}
		if len(matches) == 0 && !opts.Query.Follow {
			logfmt.Info(stdout, "No matching log lines found.")
			return 0
		}
		for _, m := range matches {
			emitLine(m)
		}
		if !opts.Query.Follow {
			return 0
		}
		if len(matches) == 0 && !opts.Query.JSON {
			logfmt.Info(stdout, "following query (no initial matches yet)")
		}
		followCtx := ctx
		var cancel context.CancelFunc
		if opts.Query.Timeout > 0 {
			followCtx, cancel = context.WithTimeout(ctx, opts.Query.Timeout)
			defer cancel()
		}
		ticker := time.NewTicker(50 * time.Millisecond)
		defer ticker.Stop()
		for {
			select {
			case <-followCtx.Done():
				return 0
			case <-ticker.C:
				next, err := QueryLines(env, opts, store)
				if err != nil {
					continue
				}
				for _, m := range next {
					emitLine(m)
				}
			}
		}
	}

	loadRecords := func() ([]ChunkRecord, error) {
		records, err := store.Load()
		if err != nil {
			return nil, err
		}
		// For --run <run-id>, include matching live dialtone-agent run files on disk alongside
		// indexed chunk records tagged with the run ID.
		if strings.TrimSpace(opts.Query.Run) != "" {
			liveRecs, liveErr := discoverLiveRunRecords(env, localHost, opts.Query, resolveNow(opts))
			if liveErr == nil && len(liveRecs) > 0 {
				seen := map[string]bool{}
				for _, rec := range records {
					if recordMatchesRun(rec, opts.Query.Run) {
						k := strings.ToLower(rec.Host) + "|" + strings.ToLower(filepath.Base(rec.SourceFile))
						seen[k] = true
					}
				}
				for _, lr := range liveRecs {
					k := strings.ToLower(lr.Host) + "|" + strings.ToLower(filepath.Base(lr.SourceFile))
					if !seen[k] {
						seen[k] = true
						records = append(records, lr)
					}
				}
			}
		}
		return QueryRecords(records, opts.Query, resolveNow(opts))
	}

	results, err := loadRecords()
	if err != nil {
		logfmt.Error(stderr, "dialtone logs query: %v", err)
		return 2
	}

	if opts.Query.JSON && !opts.Query.Follow {
		enc := json.NewEncoder(stdout)
		enc.SetIndent("", "  ")
		if err := enc.Encode(results); err != nil {
			logfmt.Error(stderr, "dialtone logs query: encode json: %v", err)
			return 1
		}
		return 0
	}

	seenRec := map[string]bool{}
	emitRec := func(rec ChunkRecord) {
		ts := rec.LastTimestamp
		if ts == "" {
			ts = rec.CapturedAt
		}
		shaCol := shortSHA(rec.SHA256)
		if shaCol == "" {
			if rec.RunID != "" {
				shaCol = "run:" + rec.RunID
			} else {
				shaCol = "(live)"
			}
		}
		ticketCol := truncateTicket(rec.BlobTicket, 48)
		if rec.Source == "live" && rec.SourceFile != "" {
			ticketCol = rec.SourceFile
		}
		k := fmt.Sprintf("%s|%s|%s|%s|%d", rec.Host, rec.App, shaCol, ts, rec.LineCount)
		if seenRec[k] {
			return
		}
		seenRec[k] = true
		if opts.Query.JSON {
			if b, err := json.Marshal(rec); err == nil {
				_, _ = stdout.Write(append(b, '\n'))
			}
		} else {
			logfmt.Info(stdout, "time=%s host=%s app=%s provider=%s model=%s lines=%d bytes=%d sha256=%s ref=%s",
				ts, rec.Host, rec.App, rec.Provider, rec.Model, rec.LineCount, rec.ByteSize, shaCol, ticketCol)
		}
	}

	if len(results) == 0 && !opts.Query.Follow {
		logfmt.Info(stdout, "No matching log chunks found.")
		return 0
	}
	for _, rec := range results {
		emitRec(rec)
	}
	if !opts.Query.Follow {
		return 0
	}
	if len(results) == 0 && !opts.Query.JSON {
		logfmt.Info(stdout, "following query index (no initial chunks yet)")
	}
	followCtx := ctx
	var cancel context.CancelFunc
	if opts.Query.Timeout > 0 {
		followCtx, cancel = context.WithTimeout(ctx, opts.Query.Timeout)
		defer cancel()
	}
	ticker := time.NewTicker(100 * time.Millisecond)
	defer ticker.Stop()
	for {
		select {
		case <-followCtx.Done():
			return 0
		case <-ticker.C:
			next, err := loadRecords()
			if err != nil {
				continue
			}
			for _, rec := range next {
				emitRec(rec)
			}
		}
	}
}

func runFetch(ctx context.Context, env Env, opts Options, stdout, stderr io.Writer) int {
	target := strings.TrimSpace(opts.Fetch.Target)
	if target == "" {
		_, _ = fmt.Fprintln(stderr, "dialtone logs fetch: missing <sha256-or-ticket>")
		return 2
	}

	store := resolveStore(env, opts)
	blobClient := resolveBlobClient(env, opts)

	var (
		ticketURI string
		digest    string
	)

	if strings.HasPrefix(target, "iroh-blobs://") {
		ticketURI = target
	} else {
		rec, err := store.FindBySHA256(target)
		if err != nil {
			_, _ = fmt.Fprintf(stderr, "dialtone logs fetch: %v\n", err)
			return 1
		}
		if rec != nil {
			ticketURI = rec.BlobTicket
			digest = "sha256:" + rec.SHA256
		} else if norm, _, normErr := NormalizeSHA256Digest(target); normErr == nil {
			digest = norm
		} else {
			_, _ = fmt.Fprintf(stderr, "dialtone logs fetch: no indexed chunk matching %q\n", target)
			return 1
		}
	}

	if ticketURI != "" {
		pullRes, err := blobClient.Pull(ctx, ticketURI)
		if err != nil {
			_, _ = fmt.Fprintf(stderr, "dialtone logs fetch: %v\n", err)
			return 1
		}
		if pullRes.Digest != "" {
			digest = pullRes.Digest
		} else if digest == "" {
			digest = DigestFromTicketURI(ticketURI)
		}
	}

	if digest == "" {
		_, _ = fmt.Fprintf(stderr, "dialtone logs fetch: could not determine sha256 digest for %q\n", target)
		return 1
	}

	data, err := blobClient.Read(ctx, digest)
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "dialtone logs fetch: %v\n", err)
		return 1
	}
	_, _ = stdout.Write(data)
	if len(data) > 0 && data[len(data)-1] != '\n' {
		_, _ = stdout.Write([]byte{'\n'})
	}
	return 0
}

func runIndex(ctx context.Context, env Env, opts Options, stdout, stderr io.Writer) int {
	store := resolveStore(env, opts)
	blobClient := resolveBlobClient(env, opts)
	host := resolveHost(env, opts)
	now := resolveNow(opts)

	switch strings.ToLower(strings.TrimSpace(opts.Index.Action)) {
	case "publish":
		manifestPath, manifest, err := store.WriteManifest(host, now)
		if err != nil {
			_, _ = fmt.Fprintf(stderr, "dialtone logs index publish: %v\n", err)
			return 1
		}
		shareRes, err := blobClient.Share(ctx, manifestPath)
		if err != nil {
			_, _ = fmt.Fprintf(stderr, "dialtone logs index publish: %v\n", err)
			return 1
		}
		if err := store.SaveManifestTicket(shareRes.TicketURI); err != nil {
			_, _ = fmt.Fprintf(stderr, "dialtone logs index publish: save ticket: %v\n", err)
			return 1
		}
		if opts.Index.JSON {
			out := map[string]any{
				"schema":       manifest.Schema,
				"host":         manifest.Host,
				"published_at": manifest.PublishedAt,
				"record_count": manifest.RecordCount,
				"digest":       shareRes.Digest,
				"blake3_hash":  shareRes.Blake3Hash,
				"ticket":       shareRes.TicketURI,
			}
			enc := json.NewEncoder(stdout)
			enc.SetIndent("", "  ")
			_ = enc.Encode(out)
		} else {
			_, _ = fmt.Fprintln(stdout, shareRes.TicketURI)
		}
		return 0

	case "import":
		ticket := strings.TrimSpace(opts.Index.Ticket)
		if ticket == "" {
			_, _ = fmt.Fprintln(stderr, "dialtone logs index import: missing <ticket>")
			return 2
		}
		return importManifestTicket(ctx, store, blobClient, ticket, opts.Index.JSON, stdout, stderr)

	case "sync":
		peer := strings.TrimSpace(opts.Index.Node)
		if err := validateNodeName(peer); err != nil {
			_, _ = fmt.Fprintf(stderr, "dialtone logs index sync: %v\n", err)
			return 2
		}
		dialtoneBin := opts.DialtoneBin
		if dialtoneBin == "" {
			dialtoneBin = resolveDialtoneBinary()
		}
		runner := opts.ExecRunner
		if runner == nil {
			runner = defaultExecRunner
		}
		var remoteOut, remoteErr bytes.Buffer
		targetOS := lookupPeerOS(ctx, env, opts, peer)
		remoteCmd := BuildRemoteDialtoneCommand(targetOS, []string{"logs", "index", "publish"})
		execArgs := []string{"exec", "--node", peer, "--", remoteCmd}
		if err := runner(ctx, dialtoneBin, execArgs, &remoteOut, &remoteErr); err != nil {
			_, _ = fmt.Fprintf(stderr, "dialtone logs index sync: remote node %q failed: %v (%s)\n", peer, err, strings.TrimSpace(remoteErr.String()))
			return 1
		}
		ticket := extractTicketFromOutput(remoteOut.String())
		if ticket == "" {
			_, _ = fmt.Fprintf(stderr, "dialtone logs index sync: remote node %q did not return a manifest ticket\n", peer)
			return 1
		}
		return importManifestTicket(ctx, store, blobClient, ticket, opts.Index.JSON, stdout, stderr)

	default:
		_, _ = fmt.Fprintln(stderr, "dialtone logs index: expected subcommand publish, import <ticket>, or sync --node <peer>")
		return 2
	}
}

func importManifestTicket(ctx context.Context, store *IndexStore, blobClient BlobClient, ticket string, asJSON bool, stdout, stderr io.Writer) int {
	pullRes, err := blobClient.Pull(ctx, ticket)
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "dialtone logs index import: %v\n", err)
		return 1
	}
	digest := pullRes.Digest
	if digest == "" {
		digest = DigestFromTicketURI(ticket)
	}
	if digest == "" {
		_, _ = fmt.Fprintf(stderr, "dialtone logs index import: could not determine manifest digest from %q\n", ticket)
		return 1
	}
	raw, err := blobClient.Read(ctx, digest)
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "dialtone logs index import: %v\n", err)
		return 1
	}
	records, err := ParseManifestBytes(raw)
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "dialtone logs index import: parse manifest: %v\n", err)
		return 1
	}
	added, skipped, total, err := store.Merge(records...)
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "dialtone logs index import: merge: %v\n", err)
		return 1
	}
	if asJSON {
		out := map[string]any{
			"ticket":   ticket,
			"imported": added,
			"skipped":  skipped,
			"total":    total,
		}
		enc := json.NewEncoder(stdout)
		enc.SetIndent("", "  ")
		_ = enc.Encode(out)
	} else {
		_, _ = fmt.Fprintf(stdout, "imported %d new record(s), skipped %d duplicate(s); total %d record(s) in index\n", added, skipped, total)
	}
	return 0
}

func extractTicketFromOutput(out string) string {
	for _, field := range strings.Fields(out) {
		clean := strings.Trim(field, `"'(),;`)
		if strings.HasPrefix(clean, "iroh-blobs://ticket/") {
			return clean
		}
	}
	return ""
}

func sanitizeFileToken(s string) string {
	var b strings.Builder
	for _, r := range strings.ToLower(strings.TrimSpace(s)) {
		if (r >= 'a' && r <= 'z') || (r >= '0' && r <= '9') || r == '-' || r == '_' {
			b.WriteRune(r)
		} else {
			b.WriteByte('_')
		}
	}
	if b.Len() == 0 {
		return "unknown"
	}
	return b.String()
}

func shortSHA(s string) string {
	s = normalizeHexSHA(s)
	if len(s) <= 12 {
		return s
	}
	return s[:12]
}

func truncateTicket(t string, max int) string {
	if len(t) <= max || max <= 3 {
		return t
	}
	return t[:max-3] + "..."
}
