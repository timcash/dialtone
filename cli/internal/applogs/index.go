package applogs

import (
	"bufio"
	"bytes"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"time"
)

// IndexManifestSchema identifies the JSON schema of a published logs index manifest.
const IndexManifestSchema = "dialtone.logs.index.v1"

// ChunkRecord stores searchable metadata for a single captured, redacted log chunk.
type ChunkRecord struct {
	Host           string `json:"host"`
	App            string `json:"app"`
	Provider       string `json:"provider"`
	Model          string `json:"model"`
	FirstTimestamp string `json:"first_timestamp"`
	LastTimestamp  string `json:"last_timestamp"`
	LineCount      int    `json:"line_count"`
	ByteSize       int64  `json:"byte_size"`
	SHA256         string `json:"sha256"`
	BlobTicket     string `json:"blob_ticket"`
	BlobHash       string `json:"blob_hash,omitempty"`
	CapturedAt     string `json:"captured_at"`
	SourceFile     string `json:"source_file,omitempty"`
	ChunkFile      string `json:"chunk_file,omitempty"`
	RunID          string `json:"run_id,omitempty"`
	Source         string `json:"source,omitempty"`
}

// IndexManifest wraps a node's index records for blob publication and cross-node import.
type IndexManifest struct {
	Schema      string        `json:"schema"`
	Host        string        `json:"host"`
	PublishedAt string        `json:"published_at"`
	RecordCount int           `json:"record_count"`
	Records     []ChunkRecord `json:"records"`
}

// QueryOptions holds filtering and sorting options for `dialtone logs query`.
type QueryOptions struct {
	Host           string
	Node           string
	Provider       string
	Model          string
	App            string
	Since          string
	Until          string
	Grep           string
	Regex          string
	IgnoreCase     bool
	Run            string
	Sort           string
	Desc           bool
	Limit          int
	JSON           bool
	Follow         bool
	FollowExplicit bool
	NoFollow       bool
	Timeout        time.Duration
}

// DefaultIndexDir returns ~/.dialtone/logs-index for env.
func DefaultIndexDir(env Env) string {
	return filepath.Join(env.HomeDir, ".dialtone", "logs-index")
}

// IndexStore manages the local pure-Go JSONL log index under ~/.dialtone/logs-index/.
type IndexStore struct {
	Dir string
}

// NewIndexStore creates an IndexStore rooted at dir.
func NewIndexStore(dir string) *IndexStore {
	return &IndexStore{Dir: dir}
}

func (s *IndexStore) IndexPath() string {
	return filepath.Join(s.Dir, "index.jsonl")
}

func (s *IndexStore) ChunksDir() string {
	return filepath.Join(s.Dir, "chunks")
}

func (s *IndexStore) ManifestPath() string {
	return filepath.Join(s.Dir, "manifest.json")
}

func (s *IndexStore) ManifestTicketPath() string {
	return filepath.Join(s.Dir, "manifest-ticket.txt")
}

// Load reads all ChunkRecords from index.jsonl, deduplicated by sha256.
func (s *IndexStore) Load() ([]ChunkRecord, error) {
	data, err := os.ReadFile(s.IndexPath())
	if err != nil {
		if os.IsNotExist(err) {
			return []ChunkRecord{}, nil
		}
		return nil, fmt.Errorf("read index %s: %w", s.IndexPath(), err)
	}
	return parseJSONLRecords(data)
}

func parseJSONLRecords(data []byte) ([]ChunkRecord, error) {
	scanner := bufio.NewScanner(bytes.NewReader(data))
	scanner.Buffer(make([]byte, 64*1024), 4*1024*1024)

	seen := make(map[string]int)
	var out []ChunkRecord
	lineNo := 0
	for scanner.Scan() {
		lineNo++
		line := strings.TrimSpace(scanner.Text())
		if line == "" {
			continue
		}
		var rec ChunkRecord
		if err := json.Unmarshal([]byte(line), &rec); err != nil {
			return nil, fmt.Errorf("parse index line %d: %w", lineNo, err)
		}
		rec.SHA256 = normalizeHexSHA(rec.SHA256)
		if rec.SHA256 == "" {
			continue
		}
		if idx, exists := seen[rec.SHA256]; exists {
			out[idx] = mergeRecord(out[idx], rec)
		} else {
			seen[rec.SHA256] = len(out)
			out = append(out, rec)
		}
	}
	if err := scanner.Err(); err != nil {
		return nil, fmt.Errorf("scan index: %w", err)
	}
	return out, nil
}

// ParseManifestBytes parses either an IndexManifest JSON document or raw JSONL ChunkRecords.
func ParseManifestBytes(data []byte) ([]ChunkRecord, error) {
	trimmed := bytes.TrimSpace(data)
	if len(trimmed) == 0 {
		return []ChunkRecord{}, nil
	}
	if trimmed[0] == '{' {
		var manifest IndexManifest
		if err := json.Unmarshal(trimmed, &manifest); err == nil && (manifest.Schema != "" || manifest.Records != nil) {
			records := make([]ChunkRecord, 0, len(manifest.Records))
			for _, rec := range manifest.Records {
				rec.SHA256 = normalizeHexSHA(rec.SHA256)
				if rec.SHA256 != "" {
					records = append(records, rec)
				}
			}
			return records, nil
		}
	}
	return parseJSONLRecords(trimmed)
}

func normalizeHexSHA(s string) string {
	s = strings.ToLower(strings.TrimSpace(s))
	return strings.TrimPrefix(s, "sha256:")
}

func mergeRecord(existing, incoming ChunkRecord) ChunkRecord {
	merged := existing
	if merged.BlobTicket == "" && incoming.BlobTicket != "" {
		merged.BlobTicket = incoming.BlobTicket
	}
	if merged.BlobHash == "" && incoming.BlobHash != "" {
		merged.BlobHash = incoming.BlobHash
	}
	if (merged.Model == "" || merged.Model == "unknown") && incoming.Model != "" && incoming.Model != "unknown" {
		merged.Model = incoming.Model
	}
	if merged.FirstTimestamp == "" && incoming.FirstTimestamp != "" {
		merged.FirstTimestamp = incoming.FirstTimestamp
	}
	if merged.LastTimestamp == "" && incoming.LastTimestamp != "" {
		merged.LastTimestamp = incoming.LastTimestamp
	}
	if merged.ChunkFile == "" && incoming.ChunkFile != "" {
		merged.ChunkFile = incoming.ChunkFile
	}
	if merged.RunID == "" && incoming.RunID != "" {
		merged.RunID = incoming.RunID
	}
	return merged
}

// Merge appends/merges incoming records into index.jsonl, deduplicated by sha256.
// Returns (added, skipped, total, err).
func (s *IndexStore) Merge(incoming ...ChunkRecord) (int, int, int, error) {
	if err := os.MkdirAll(s.Dir, 0o755); err != nil {
		return 0, 0, 0, fmt.Errorf("create index dir %s: %w", s.Dir, err)
	}
	existing, err := s.Load()
	if err != nil {
		return 0, 0, 0, err
	}
	indexBySHA := make(map[string]int, len(existing))
	for i, rec := range existing {
		indexBySHA[normalizeHexSHA(rec.SHA256)] = i
	}

	added := 0
	skipped := 0
	for _, rec := range incoming {
		rec.SHA256 = normalizeHexSHA(rec.SHA256)
		if rec.SHA256 == "" {
			continue
		}
		if idx, exists := indexBySHA[rec.SHA256]; exists {
			existing[idx] = mergeRecord(existing[idx], rec)
			skipped++
		} else {
			indexBySHA[rec.SHA256] = len(existing)
			existing = append(existing, rec)
			added++
		}
	}

	var buf bytes.Buffer
	for _, rec := range existing {
		b, err := json.Marshal(rec)
		if err != nil {
			return 0, 0, 0, fmt.Errorf("marshal index record: %w", err)
		}
		buf.Write(b)
		buf.WriteByte('\n')
	}
	if err := atomicWriteFile(s.IndexPath(), buf.Bytes(), 0o600); err != nil {
		return 0, 0, 0, fmt.Errorf("write index %s: %w", s.IndexPath(), err)
	}
	return added, skipped, len(existing), nil
}

// WriteManifest writes manifest.json atomically from the current local index.
func (s *IndexStore) WriteManifest(host string, now time.Time) (string, IndexManifest, error) {
	if err := os.MkdirAll(s.Dir, 0o755); err != nil {
		return "", IndexManifest{}, fmt.Errorf("create index dir %s: %w", s.Dir, err)
	}
	records, err := s.Load()
	if err != nil {
		return "", IndexManifest{}, err
	}
	// Sanitize local filesystem paths before sharing manifest across nodes.
	sharedRecords := make([]ChunkRecord, len(records))
	for i, rec := range records {
		rec.ChunkFile = ""
		rec.SourceFile = ""
		rec.Source = ""
		sharedRecords[i] = rec
	}
	manifest := IndexManifest{
		Schema:      IndexManifestSchema,
		Host:        host,
		PublishedAt: now.UTC().Format(time.RFC3339),
		RecordCount: len(sharedRecords),
		Records:     sharedRecords,
	}
	raw, err := json.MarshalIndent(manifest, "", "  ")
	if err != nil {
		return "", IndexManifest{}, fmt.Errorf("marshal manifest: %w", err)
	}
	raw = append(raw, '\n')
	if err := atomicWriteFile(s.ManifestPath(), raw, 0o600); err != nil {
		return "", IndexManifest{}, fmt.Errorf("write manifest %s: %w", s.ManifestPath(), err)
	}
	return s.ManifestPath(), manifest, nil
}

// SaveManifestTicket saves the most recently published manifest blob ticket locally.
func (s *IndexStore) SaveManifestTicket(ticket string) error {
	if err := os.MkdirAll(s.Dir, 0o755); err != nil {
		return err
	}
	return atomicWriteFile(s.ManifestTicketPath(), []byte(strings.TrimSpace(ticket)+"\n"), 0o600)
}

// FindBySHA256 looks up a record by exact SHA-256 (with or without sha256: prefix)
// or by unique hex prefix (at least 6 characters).
func (s *IndexStore) FindBySHA256(query string) (*ChunkRecord, error) {
	needle := normalizeHexSHA(query)
	if len(needle) < 6 {
		return nil, fmt.Errorf("sha256 query %q is too short (minimum 6 hex chars)", query)
	}
	records, err := s.Load()
	if err != nil {
		return nil, err
	}
	var matches []ChunkRecord
	for _, rec := range records {
		if rec.SHA256 == needle {
			cp := rec
			return &cp, nil
		}
		if strings.HasPrefix(rec.SHA256, needle) {
			matches = append(matches, rec)
		}
	}
	if len(matches) == 1 {
		cp := matches[0]
		return &cp, nil
	}
	if len(matches) > 1 {
		return nil, fmt.Errorf("sha256 prefix %q is ambiguous (%d matching records)", query, len(matches))
	}
	return nil, nil
}

func atomicWriteFile(path string, data []byte, perm os.FileMode) error {
	dir := filepath.Dir(path)
	tmp, err := os.CreateTemp(dir, ".tmp-*")
	if err != nil {
		return err
	}
	tmpName := tmp.Name()
	cleanup := true
	defer func() {
		if cleanup {
			_ = os.Remove(tmpName)
		}
	}()
	if _, err := tmp.Write(data); err != nil {
		_ = tmp.Close()
		return err
	}
	if err := tmp.Chmod(perm); err != nil {
		// Chmod may be a no-op or partial on Windows; ignore only if file write succeeded.
		_ = err
	}
	if err := tmp.Close(); err != nil {
		return err
	}
	if err := os.Rename(tmpName, path); err != nil {
		return err
	}
	cleanup = false
	return nil
}

// ParseSince parses either a relative duration (e.g. "2h", "30m", "7d") or an
// RFC3339 / ISO timestamp (e.g. "2026-12-08T10:00:00Z" or "2026-12-08T10:00").
func ParseSince(raw string, now time.Time) (time.Time, error) {
	return ParseTimeBound(raw, now, "--since")
}

// ParseTimeBound parses a time boundary for --since or --until.
// Supported forms:
//   - RFC3339 / RFC3339Nano (e.g. 2026-12-08T10:00:00Z, 2026-12-08T10:00:00-08:00)
//   - UTC timestamp without offset: YYYY-MM-DDTHH:MM, YYYY-MM-DDTHH:MM:SS, YYYY-MM-DD HH:MM, YYYY-MM-DD HH:MM:SS, YYYY-MM-DD
//   - Relative durations from now: Go durations (30s, 5m, 2h) or day suffix (7d)
func ParseTimeBound(raw string, now time.Time, flagName string) (time.Time, error) {
	s := strings.TrimSpace(raw)
	if s == "" {
		return time.Time{}, nil
	}
	if flagName == "" {
		flagName = "--since"
	}
	if t, err := time.Parse(time.RFC3339Nano, s); err == nil {
		return t.UTC(), nil
	}
	for _, layout := range []string{
		"2006-01-02T15:04:05",
		"2006-01-02T15:04",
		"2006-01-02 15:04:05",
		"2006-01-02 15:04",
		"2006-01-02",
	} {
		if t, err := time.Parse(layout, s); err == nil {
			return t.UTC(), nil
		}
	}
	// Support day suffix like "7d" in addition to standard Go durations.
	if strings.HasSuffix(strings.ToLower(s), "d") {
		numStr := strings.TrimSuffix(strings.ToLower(s), "d")
		if days, err := strconv.ParseFloat(numStr, 64); err == nil && days > 0 {
			return now.UTC().Add(-time.Duration(days * float64(24*time.Hour))), nil
		}
	}
	d, err := time.ParseDuration(s)
	if err != nil || d <= 0 {
		return time.Time{}, fmt.Errorf("invalid %s %q (use duration like 2h, RFC3339, or 2026-12-08T10:00)", flagName, raw)
	}
	return now.UTC().Add(-d), nil
}

func recordMatchesRun(rec ChunkRecord, runID string) bool {
	needle := strings.TrimSpace(runID)
	if needle == "" {
		return true
	}
	if rec.RunID != "" && strings.EqualFold(strings.TrimSpace(rec.RunID), needle) {
		return true
	}
	if rec.SourceFile != "" && MatchAgentRunID(rec.SourceFile, needle) {
		return true
	}
	return false
}

// EffectiveRecordTime returns the record's LastTimestamp if parseable, else CapturedAt.
func EffectiveRecordTime(rec ChunkRecord) time.Time {
	for _, raw := range []string{rec.LastTimestamp, rec.CapturedAt, rec.FirstTimestamp} {
		if s := strings.TrimSpace(raw); s != "" {
			if t, err := time.Parse(time.RFC3339Nano, s); err == nil {
				return t.UTC()
			}
		}
	}
	return time.Time{}
}

// QueryRecords filters, sorts, and limits index records according to q.
func QueryRecords(records []ChunkRecord, q QueryOptions, now time.Time) ([]ChunkRecord, error) {
	sortField := strings.ToLower(strings.TrimSpace(q.Sort))
	if sortField == "" {
		sortField = "time"
	}
	switch sortField {
	case "time", "host", "app", "provider", "model":
	default:
		return nil, fmt.Errorf("invalid --sort %q (valid: time, host, app, provider, model)", q.Sort)
	}

	var cutoff, untilTime time.Time
	if strings.TrimSpace(q.Since) != "" {
		var err error
		cutoff, err = ParseTimeBound(q.Since, now, "--since")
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
	if !cutoff.IsZero() && !untilTime.IsZero() && untilTime.Before(cutoff) {
		return nil, fmt.Errorf("--until (%s) must not be before --since (%s)", untilTime.Format(time.RFC3339), cutoff.Format(time.RFC3339))
	}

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

	filtered := make([]ChunkRecord, 0, len(records))
	for _, rec := range records {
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
		if !cutoff.IsZero() || !untilTime.IsZero() {
			recTime := EffectiveRecordTime(rec)
			if recTime.IsZero() {
				continue
			}
			if !cutoff.IsZero() && recTime.Before(cutoff) {
				continue
			}
			if !untilTime.IsZero() && recTime.After(untilTime) {
				continue
			}
		}
		filtered = append(filtered, rec)
	}

	sort.Slice(filtered, func(i, j int) bool {
		a, b := filtered[i], filtered[j]
		cmp := compareRecords(a, b, sortField)
		if q.Desc {
			return cmp > 0
		}
		return cmp < 0
	})

	if q.Limit > 0 && len(filtered) > q.Limit {
		filtered = filtered[:q.Limit]
	}
	return filtered, nil
}

func compareRecords(a, b ChunkRecord, sortField string) int {
	switch sortField {
	case "host":
		if c := strings.Compare(strings.ToLower(a.Host), strings.ToLower(b.Host)); c != 0 {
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
		ta, tb := EffectiveRecordTime(a), EffectiveRecordTime(b)
		if !ta.Equal(tb) {
			if ta.Before(tb) {
				return -1
			}
			return 1
		}
	}
	// Deterministic tie-breakers: time -> host -> app -> sha256
	ta, tb := EffectiveRecordTime(a), EffectiveRecordTime(b)
	if !ta.Equal(tb) {
		if ta.Before(tb) {
			return -1
		}
		return 1
	}
	if c := strings.Compare(strings.ToLower(a.Host), strings.ToLower(b.Host)); c != 0 {
		return c
	}
	if c := strings.Compare(strings.ToLower(a.App), strings.ToLower(b.App)); c != 0 {
		return c
	}
	return strings.Compare(a.SHA256, b.SHA256)
}
