package applogs

import (
	"bufio"
	"context"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strconv"
	"strings"
	"time"

	"github.com/timcash/dialtone/cli/internal/logfmt"
)

const maxLineQueryFileBytes int64 = 4 * 1024 * 1024

// LogLineMatch represents a single redacted log line returned by line-level
// `dialtone logs query` (--grep / --regex) or `dialtone logs agent`.
type LogLineMatch struct {
	Node       string `json:"node"`
	App        string `json:"app"`
	Provider   string `json:"provider,omitempty"`
	Model      string `json:"model,omitempty"`
	File       string `json:"file"`
	LineNumber int    `json:"line_number,omitempty"`
	Timestamp  string `json:"timestamp"`
	TimeSource string `json:"time_source,omitempty"` // "parsed" or "mtime"
	RunID      string `json:"run_id,omitempty"`
	Source     string `json:"source,omitempty"` // "live" or "index"
	Text       string `json:"text"`
}

// isLineQuery reports whether QueryOptions requires reading and matching individual log lines.
func isLineQuery(q QueryOptions) bool {
	return strings.TrimSpace(q.Grep) != "" || strings.TrimSpace(q.Regex) != ""
}

// QueryLines searches redacted log lines from live app log files on disk and locally cached
// index chunks, combining all supplied filters with AND semantics.
func QueryLines(env Env, opts Options, store *IndexStore) ([]LogLineMatch, error) {
	q := opts.Query
	now := resolveNow(opts)

	sortField := strings.ToLower(strings.TrimSpace(q.Sort))
	if sortField == "" {
		sortField = "time"
	}
	switch sortField {
	case "time", "host", "app", "provider", "model":
	default:
		return nil, fmt.Errorf("invalid --sort %q (valid: time, host, app, provider, model)", q.Sort)
	}

	var sinceTime, untilTime time.Time
	if strings.TrimSpace(q.Since) != "" {
		var err error
		sinceTime, err = ParseTimeBound(q.Since, now, "--since")
		if err != nil {
			return nil, err
		}
	}
	if strings.TrimSpace(q.Until) != "" {
		var err error
		untilTime, err = ParseTimeBound(q.Until, now, "--until")
		if err != nil {
			return nil, err
		}
	}
	if !sinceTime.IsZero() && !untilTime.IsZero() && untilTime.Before(sinceTime) {
		return nil, fmt.Errorf("--until (%s) must not be before --since (%s)", untilTime.Format(time.RFC3339), sinceTime.Format(time.RFC3339))
	}

	var re *regexp.Regexp
	if strings.TrimSpace(q.Regex) != "" {
		pattern := q.Regex
		if q.IgnoreCase && !strings.HasPrefix(pattern, "(?i)") {
			pattern = "(?i)" + pattern
		}
		var err error
		re, err = regexp.Compile(pattern)
		if err != nil {
			return nil, fmt.Errorf("invalid --regex %q: %w", q.Regex, err)
		}
	}

	grepNeedle := q.Grep
	grepLower := strings.ToLower(grepNeedle)

	hostFilter := strings.ToLower(strings.TrimSpace(q.Host))
	providerFilter := strings.ToLower(strings.TrimSpace(q.Provider))
	modelFilter := strings.ToLower(strings.TrimSpace(q.Model))
	runFilter := strings.TrimSpace(q.Run)
	appFilter := strings.ToLower(strings.TrimSpace(q.App))
	if appFilter != "" {
		if spec, ok := ResolveApp(appFilter); ok {
			appFilter = spec.Name
		}
	}

	matchLine := func(text string) bool {
		if grepNeedle != "" {
			if q.IgnoreCase {
				if !strings.Contains(strings.ToLower(text), grepLower) {
					return false
				}
			} else if !strings.Contains(text, grepNeedle) {
				return false
			}
		}
		if re != nil && !re.MatchString(text) {
			return false
		}
		return true
	}

	localHost := resolveHost(env, opts)
	var matches []LogLineMatch
	scannedLiveFiles := map[string]bool{}

	// 1. Scan live log files on this host when --host is unset or targets the local host.
	if hostFilter == "" || strings.EqualFold(localHost, hostFilter) {
		specs := selectQuerySpecs(appFilter, providerFilter, runFilter)
		for _, spec := range specs {
			includeSkipped := runFilter != ""
			candidates := DiscoverLogs(env, spec, includeSkipped)
			for _, cand := range candidates {
				if runFilter != "" && !MatchAgentRunID(cand.path, runFilter) {
					continue
				}
				rawLines, cleanLines, err := readRedactedFileLines(cand.path, spec.Format, maxLineQueryFileBytes)
				if err != nil || len(cleanLines) == 0 {
					continue
				}
				fileModel := ExtractModel(rawLines, cleanLines)
				if modelFilter != "" && !strings.Contains(strings.ToLower(fileModel), modelFilter) {
					continue
				}
				displayFile := displayFileNameForSpec(spec.Name, cand.path)
				runID := ""
				if spec.Name == "dialtone-agent" {
					runID = ExtractAgentRunID(cand.path)
				}
				scannedLiveFiles[strings.ToLower(localHost)+"|"+spec.Name+"|"+strings.ToLower(filepath.Base(cand.path))] = true

				for idx, line := range cleanLines {
					if !matchLine(line) {
						continue
					}
					lineTime, timeSource := resolveLineTime(line, cand.modTime)
					if !sinceTime.IsZero() && lineTime.Before(sinceTime) {
						continue
					}
					if !untilTime.IsZero() && lineTime.After(untilTime) {
						continue
					}
					matches = append(matches, LogLineMatch{
						Node:       localHost,
						App:        spec.Name,
						Provider:   ProviderForApp(spec.Name),
						Model:      fileModel,
						File:       displayFile,
						LineNumber: idx + 1,
						Timestamp:  lineTime.UTC().Format(time.RFC3339),
						TimeSource: timeSource,
						RunID:      runID,
						Source:     "live",
						Text:       line,
					})
				}
			}
		}
	}

	// 2. Also scan locally stored index chunk files for records not already covered by live scan
	// (e.g. historical chunks or chunks recorded under another host name).
	if store != nil {
		if recs, err := store.Load(); err == nil {
			for _, rec := range recs {
				if rec.ChunkFile == "" {
					continue
				}
				if hostFilter != "" && strings.ToLower(rec.Host) != hostFilter {
					continue
				}
				if providerFilter != "" && strings.ToLower(rec.Provider) != providerFilter {
					continue
				}
				if appFilter != "" && strings.ToLower(rec.App) != appFilter {
					continue
				}
				if modelFilter != "" && !strings.Contains(strings.ToLower(rec.Model), modelFilter) {
					continue
				}
				if runFilter != "" && !recordMatchesRun(rec, runFilter) {
					continue
				}
				liveKey := strings.ToLower(rec.Host) + "|" + strings.ToLower(rec.App) + "|" + strings.ToLower(filepath.Base(rec.SourceFile))
				if rec.SourceFile != "" && scannedLiveFiles[liveKey] {
					continue
				}
				info, err := os.Stat(rec.ChunkFile)
				if err != nil || info.IsDir() || !IsPathSafe(rec.ChunkFile) {
					continue
				}
				_, cleanLines, err := readRedactedFileLines(rec.ChunkFile, FormatPlain, maxLineQueryFileBytes)
				if err != nil || len(cleanLines) == 0 {
					continue
				}
				fallbackTime := EffectiveRecordTime(rec)
				if fallbackTime.IsZero() {
					fallbackTime = info.ModTime().UTC()
				}
				fileName := rec.SourceFile
				if fileName == "" {
					fileName = filepath.Base(rec.ChunkFile)
				}
				for idx, line := range cleanLines {
					if !matchLine(line) {
						continue
					}
					lineTime, timeSource := resolveLineTime(line, fallbackTime)
					if !sinceTime.IsZero() && lineTime.Before(sinceTime) {
						continue
					}
					if !untilTime.IsZero() && lineTime.After(untilTime) {
						continue
					}
					matches = append(matches, LogLineMatch{
						Node:       rec.Host,
						App:        rec.App,
						Provider:   rec.Provider,
						Model:      rec.Model,
						File:       fileName,
						LineNumber: idx + 1,
						Timestamp:  lineTime.UTC().Format(time.RFC3339),
						TimeSource: timeSource,
						RunID:      rec.RunID,
						Source:     "index",
						Text:       line,
					})
				}
			}
		}
	}

	sortLineMatches(matches, sortField, q.Desc)
	if q.Limit > 0 && len(matches) > q.Limit {
		matches = matches[:q.Limit]
	}
	return matches, nil
}

func selectQuerySpecs(appFilter, providerFilter, runFilter string) []*AppSpec {
	var out []*AppSpec
	for i := range Apps {
		spec := &Apps[i]
		if runFilter != "" && spec.Name != "dialtone-agent" {
			continue
		}
		if appFilter != "" && spec.Name != appFilter {
			continue
		}
		if providerFilter != "" && strings.ToLower(ProviderForApp(spec.Name)) != providerFilter {
			continue
		}
		out = append(out, spec)
	}
	return out
}

func displayFileNameForSpec(appName, fullPath string) string {
	base := filepath.Base(fullPath)
	lowerBase := strings.ToLower(base)
	if appName == "dialtone-agent" && (lowerBase == "combined.log" || lowerBase == "stdout.log" || lowerBase == "stderr.log") {
		parent := filepath.Base(filepath.Dir(fullPath))
		if parent != "" && parent != "." && parent != string(filepath.Separator) {
			return parent + "/" + base
		}
	}
	if appName == "agy-jobs" {
		parent := filepath.Base(filepath.Dir(fullPath))
		if parent != "" && parent != "." && parent != string(filepath.Separator) {
			return parent + "/" + base
		}
	}
	return base
}

// resolveLineTime returns the parsed UTC timestamp from line when present ("parsed"),
// or falls back to fallbackTime UTC ("mtime").
func resolveLineTime(line string, fallbackTime time.Time) (time.Time, string) {
	if ts, ok := ParseTimestampFromLine(line, fallbackTime); ok {
		return ts.UTC(), "parsed"
	}
	return fallbackTime.UTC(), "mtime"
}

// readRedactedFileLines reads up to the trailing maxBytes of path, formats Claude JSONL if
// applicable, and runs every line through LineRedactor before returning.
func readRedactedFileLines(path string, format OutputFormat, maxBytes int64) (rawForModel []string, cleanLines []string, err error) {
	if !IsPathSafe(path) {
		return nil, nil, fmt.Errorf("refused by never-read policy: %s", path)
	}
	f, err := os.Open(path)
	if err != nil {
		return nil, nil, err
	}
	defer f.Close()

	info, err := f.Stat()
	if err != nil {
		return nil, nil, err
	}
	size := info.Size()
	if size == 0 {
		return nil, nil, nil
	}

	skipFirstPartial := false
	if maxBytes > 0 && size > maxBytes {
		if _, err := f.Seek(size-maxBytes, io.SeekStart); err != nil {
			return nil, nil, err
		}
		skipFirstPartial = true
	}

	rawData, err := io.ReadAll(f)
	if err != nil {
		return nil, nil, err
	}
	rawData = normalizeTextBytes(rawData)

	scanner := bufio.NewScanner(strings.NewReader(string(rawData)))
	scanner.Buffer(make([]byte, 64*1024), 1024*1024)
	isClaudeJSONL := format == FormatClaudeJSONL && strings.EqualFold(fileExt(path), ".jsonl")
	redactor := NewLineRedactor()

	first := true
	for scanner.Scan() {
		raw := strings.TrimSuffix(scanner.Text(), "\r")
		if first && skipFirstPartial {
			first = false
			continue
		}
		first = false

		if isClaudeJSONL {
			rawForModel = append(rawForModel, raw)
			if summary, ok := FormatClaudeJSONLLine(raw); ok {
				if clean, emit := redactor.RedactLine(summary); emit {
					cleanLines = append(cleanLines, clean)
				}
			}
			continue
		}
		if clean, emit := redactor.RedactLine(raw); emit {
			cleanLines = append(cleanLines, clean)
		}
	}
	if err := scanner.Err(); err != nil {
		return nil, nil, err
	}
	return rawForModel, cleanLines, nil
}

// discoverLiveRunRecords synthesizes ChunkRecords for live dialtone-agent files matching q.Run
// so `dialtone logs query --run <run-id>` finds both indexed chunks and live run logs on disk.
func discoverLiveRunRecords(env Env, localHost string, q QueryOptions, now time.Time) ([]ChunkRecord, error) {
	runID := strings.TrimSpace(q.Run)
	if runID == "" {
		return nil, nil
	}
	hostFilter := strings.ToLower(strings.TrimSpace(q.Host))
	if hostFilter != "" && !strings.EqualFold(localHost, hostFilter) {
		return nil, nil
	}
	appFilter := strings.ToLower(strings.TrimSpace(q.App))
	if appFilter != "" {
		if spec, ok := ResolveApp(appFilter); ok {
			appFilter = spec.Name
		}
		if appFilter != "dialtone-agent" {
			return nil, nil
		}
	}
	providerFilter := strings.ToLower(strings.TrimSpace(q.Provider))
	if providerFilter != "" && providerFilter != "dialtone" {
		return nil, nil
	}

	spec, ok := ResolveApp("dialtone-agent")
	if !ok {
		return nil, nil
	}
	candidates := DiscoverLogs(env, spec, true)
	var out []ChunkRecord
	for _, cand := range candidates {
		if !MatchAgentRunID(cand.path, runID) {
			continue
		}
		rawLines, cleanLines, err := readRedactedFileLines(cand.path, spec.Format, maxLineQueryFileBytes)
		if err != nil {
			continue
		}
		info, statErr := os.Stat(cand.path)
		var byteSize int64
		if statErr == nil {
			byteSize = info.Size()
		}
		firstTS, lastTS := ExtractTimestamps(cleanLines, cand.modTime)
		if lastTS == "" {
			lastTS = cand.modTime.UTC().Format(time.RFC3339)
		}
		if firstTS == "" {
			firstTS = lastTS
		}
		extractedRun := ExtractAgentRunID(cand.path)
		if extractedRun == "" {
			extractedRun = runID
		}
		out = append(out, ChunkRecord{
			Host:           localHost,
			App:            spec.Name,
			Provider:       ProviderForApp(spec.Name),
			Model:          ExtractModel(rawLines, cleanLines),
			FirstTimestamp: firstTS,
			LastTimestamp:  lastTS,
			LineCount:      len(cleanLines),
			ByteSize:       byteSize,
			SHA256:         "",
			BlobTicket:     "(live)",
			CapturedAt:     cand.modTime.UTC().Format(time.RFC3339),
			SourceFile:     displayFileNameForSpec(spec.Name, cand.path),
			RunID:          extractedRun,
			Source:         "live",
		})
	}
	return out, nil
}

func sortLineMatches(matches []LogLineMatch, sortField string, desc bool) {
	sort.Slice(matches, func(i, j int) bool {
		cmp := compareLineMatches(matches[i], matches[j], sortField)
		if desc {
			return cmp > 0
		}
		return cmp < 0
	})
}

func compareLineMatches(a, b LogLineMatch, sortField string) int {
	switch sortField {
	case "host":
		if c := strings.Compare(strings.ToLower(a.Node), strings.ToLower(b.Node)); c != 0 {
			return c
		}
	case "app":
		if c := strings.Compare(strings.ToLower(a.App), strings.ToLower(b.App)); c != 0 {
			return c
		}
	case "provider":
		if c := strings.Compare(strings.ToLower(a.Provider), strings.ToLower(b.Provider)); c != 0 {
			return c
		}
	case "model":
		if c := strings.Compare(strings.ToLower(a.Model), strings.ToLower(b.Model)); c != 0 {
			return c
		}
	case "time":
		if c := compareRFC3339(a.Timestamp, b.Timestamp); c != 0 {
			return c
		}
	}
	if c := compareRFC3339(a.Timestamp, b.Timestamp); c != 0 {
		return c
	}
	if c := strings.Compare(strings.ToLower(a.Node), strings.ToLower(b.Node)); c != 0 {
		return c
	}
	if c := strings.Compare(strings.ToLower(a.App), strings.ToLower(b.App)); c != 0 {
		return c
	}
	if c := strings.Compare(a.File, b.File); c != 0 {
		return c
	}
	if a.LineNumber != b.LineNumber {
		if a.LineNumber < b.LineNumber {
			return -1
		}
		return 1
	}
	return strings.Compare(a.Text, b.Text)
}

func compareRFC3339(a, b string) int {
	ta, errA := time.Parse(time.RFC3339Nano, a)
	tb, errB := time.Parse(time.RFC3339Nano, b)
	if errA == nil && errB == nil {
		if ta.Before(tb) {
			return -1
		}
		if ta.After(tb) {
			return 1
		}
		return 0
	}
	return strings.Compare(a, b)
}

func runRemoteQuery(ctx context.Context, env Env, opts Options, stdout, stderr io.Writer) int {
	node := strings.TrimSpace(opts.Query.Node)
	if err := validateNodeName(node); err != nil {
		logfmt.Error(stderr, "dialtone logs query: %v", err)
		return 2
	}

	subArgs := []string{"logs", "query"}
	hostVal := strings.TrimSpace(opts.Query.Host)
	if hostVal == "" {
		hostVal = node
	}
	subArgs = append(subArgs, "--host", hostVal)
	if opts.Query.Provider != "" {
		subArgs = append(subArgs, "--provider", opts.Query.Provider)
	}
	if opts.Query.Model != "" {
		subArgs = append(subArgs, "--model", opts.Query.Model)
	}
	if opts.Query.App != "" {
		subArgs = append(subArgs, "--app", opts.Query.App)
	}
	if opts.Query.Since != "" {
		subArgs = append(subArgs, "--since", opts.Query.Since)
	}
	if opts.Query.Until != "" {
		subArgs = append(subArgs, "--until", opts.Query.Until)
	}
	if opts.Query.Grep != "" {
		subArgs = append(subArgs, "--grep", opts.Query.Grep)
	}
	if opts.Query.Regex != "" {
		subArgs = append(subArgs, "--regex", opts.Query.Regex)
	}
	if opts.Query.IgnoreCase {
		subArgs = append(subArgs, "-i")
	}
	if opts.Query.Run != "" {
		subArgs = append(subArgs, "--run", opts.Query.Run)
	}
	if opts.Query.Sort != "" && opts.Query.Sort != "time" {
		subArgs = append(subArgs, "--sort", opts.Query.Sort)
	}
	if opts.Query.Desc {
		subArgs = append(subArgs, "--desc")
	}
	if opts.Query.Limit > 0 {
		subArgs = append(subArgs, "--limit", strconv.Itoa(opts.Query.Limit))
	}
	if opts.Query.JSON {
		subArgs = append(subArgs, "--json")
	}
	if opts.Query.NoFollow {
		subArgs = append(subArgs, "--no-follow")
	} else if opts.Query.FollowExplicit {
		subArgs = append(subArgs, "--follow")
	}
	if opts.Query.Timeout > 0 {
		subArgs = append(subArgs, "--timeout", opts.Query.Timeout.String())
	}

	targetOS := lookupPeerOS(ctx, env, opts, node)
	remoteCmd := BuildRemoteDialtoneCommand(targetOS, subArgs)
	execArgs := []string{"exec", "--node", node, "--", remoteCmd}

	dialtoneBin := opts.DialtoneBin
	if dialtoneBin == "" {
		dialtoneBin = resolveDialtoneBinary()
	}
	runner := opts.ExecRunner
	if runner == nil {
		runner = defaultExecRunner
	}

	if err := runner(ctx, dialtoneBin, execArgs, stdout, stderr); err != nil {
		logfmt.Error(stderr, "dialtone logs query: remote node %q failed: %v", node, err)
		return 1
	}
	return 0
}
