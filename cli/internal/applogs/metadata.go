package applogs

import (
	"encoding/json"
	"regexp"
	"strconv"
	"strings"
	"time"
)

// ProviderForApp maps a canonical app name (or alias) to its provider identifier.
func ProviderForApp(appName string) string {
	name := strings.ToLower(strings.TrimSpace(appName))
	if spec, ok := ResolveApp(name); ok {
		name = spec.Name
	}
	switch {
	case name == "claude" || name == "claude-code":
		return "anthropic"
	case name == "chatgpt" || name == "codex-cli":
		return "openai"
	case name == "grok-bot" || name == "grok-cli":
		return "x"
	case name == "os":
		return "os"
	case name == "antigravity" || name == "agy" || name == "agy-jobs" || name == "gemini-cli":
		return "google"
	case strings.HasPrefix(name, "dialtone-"):
		return "dialtone"
	default:
		return "unknown"
	}
}

var (
	// Explicit well-known model ID families across providers.
	reKnownModel = regexp.MustCompile(
		`(?i)\b(` +
			`claude-(?:opus|sonnet|haiku|3|4|5)[a-z0-9._-]*` +
			`|gemini-[0-9][a-z0-9._-]*` +
			`|gpt-[0-9][a-z0-9._-]*` +
			`|o[134](?:-(?:mini|pro|preview|high|low|medium))[a-z0-9._-]*` +
			`|codex-(?:mini|max|1|2)[a-z0-9._-]*` +
			`|grok-[0-9][a-z0-9._-]*` +
			`)\b`,
	)

	// Explicit key/value model fields like model=gpt-5 or "model":"claude-opus-5-5".
	reKVModel = regexp.MustCompile(`(?i)(?:"model"|\bmodel)\s*[:=]\s*"?([A-Za-z0-9][A-Za-z0-9._:/-]{1,80})"?`)

	// Human-readable model labels in UI/CLI logs, e.g. label="Gemini 4 Neon (High)".
	reModelLabel = regexp.MustCompile(`(?i)\blabel\s*=\s*"((?:gemini|claude|gpt|grok|codex|o[134])\b[^"\r\n]{1,60})"`)

	reRFC3339Line = regexp.MustCompile(`\b(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2}))\b`)
	reSpaceTSLine = regexp.MustCompile(`\b(\d{4}[-/]\d{2}[-/]\d{2}[ T]\d{2}:\d{2}:\d{2}(?:\.\d{1,9})?)\b`)
	// glog prefix: I1206 17:46:42.286609
	reGlogTSLine = regexp.MustCompile(`^[IWEF](\d{2})(\d{2})\s+(\d{2}:\d{2}:\d{2}(?:\.\d+)?)\b`)
	// Android logcat prefix: 12-07 11:21:17.383
	reLogcatTSLine = regexp.MustCompile(`^(\d{2})-(\d{2})\s+(\d{2}:\d{2}:\d{2}(?:\.\d+)?)\b`)
)

var ignoredModelTokens = map[string]bool{
	"id":          true,
	"name":        true,
	"type":        true,
	"version":     true,
	"resolved":    true,
	"override":    true,
	"default":     true,
	"auto":        true,
	"unknown":     true,
	"none":        true,
	"null":        true,
	"nil":         true,
	"true":        true,
	"false":       true,
	"config":      true,
	"selector":    true,
	"list":        true,
	"error":       true,
	"redacted":    true,
	"[redacted]":  true,
	"<synthetic>": true,
	"synthetic":   true,
}

func normalizeModelCandidate(raw string) string {
	s := strings.TrimSpace(raw)
	s = strings.Trim(s, `"'.,;:)[]{}<>`)
	if s == "" || len(s) > 80 {
		return ""
	}
	// Strip optional provider prefix like "models/gemini-2.5-pro" or "anthropic/claude-sonnet-4-5".
	if idx := strings.LastIndex(s, "/"); idx >= 0 && idx+1 < len(s) {
		s = s[idx+1:]
	}
	lower := strings.ToLower(s)
	if ignoredModelTokens[lower] {
		return ""
	}
	if strings.ContainsAny(lower, " \t\r\n<>") {
		return ""
	}
	// Reject file names or hex-only hashes.
	if strings.HasSuffix(lower, ".log") || strings.HasSuffix(lower, ".jsonl") || strings.HasSuffix(lower, ".go") {
		return ""
	}
	// Must contain at least one letter and either a digit or hyphen (typical of model identifiers).
	hasLetter := false
	hasDigitOrDash := false
	for _, r := range lower {
		if r >= 'a' && r <= 'z' {
			hasLetter = true
		}
		if (r >= '0' && r <= '9') || r == '-' {
			hasDigitOrDash = true
		}
	}
	if !hasLetter || !hasDigitOrDash {
		return ""
	}
	return lower
}

func extractModelFromJSONObj(obj map[string]any) string {
	if obj == nil {
		return ""
	}
	if s := normalizeModelCandidate(stringVal(obj["model"])); s != "" {
		return s
	}
	for _, key := range []string{"message", "data", "config", "request", "response", "metadata"} {
		if nested, ok := obj[key].(map[string]any); ok {
			if s := normalizeModelCandidate(stringVal(nested["model"])); s != "" {
				return s
			}
		}
	}
	return ""
}

func normalizeHumanModelLabel(raw string) string {
	s := strings.ToLower(strings.TrimSpace(raw))
	if s == "" {
		return ""
	}
	var b strings.Builder
	prevDash := false
	for _, r := range s {
		if (r >= 'a' && r <= 'z') || (r >= '0' && r <= '9') || r == '.' {
			b.WriteRune(r)
			prevDash = false
		} else if !prevDash && b.Len() > 0 {
			b.WriteByte('-')
			prevDash = true
		}
	}
	slug := strings.Trim(b.String(), "-")
	return normalizeModelCandidate(slug)
}

func extractModelFromLine(line string) string {
	trimmed := strings.TrimSpace(line)
	if trimmed == "" {
		return ""
	}
	if strings.HasPrefix(trimmed, "{") && strings.Contains(trimmed, `"model"`) {
		var obj map[string]any
		if err := json.Unmarshal([]byte(trimmed), &obj); err == nil {
			if m := extractModelFromJSONObj(obj); m != "" {
				return m
			}
		}
	}
	if matches := reKnownModel.FindAllStringSubmatch(trimmed, -1); len(matches) > 0 {
		for i := len(matches) - 1; i >= 0; i-- {
			if m := normalizeModelCandidate(matches[i][1]); m != "" {
				return m
			}
		}
	}
	if matches := reKVModel.FindAllStringSubmatch(trimmed, -1); len(matches) > 0 {
		for i := len(matches) - 1; i >= 0; i-- {
			if m := normalizeModelCandidate(matches[i][1]); m != "" {
				return m
			}
		}
	}
	if matches := reModelLabel.FindAllStringSubmatch(trimmed, -1); len(matches) > 0 {
		for i := len(matches) - 1; i >= 0; i-- {
			if m := normalizeHumanModelLabel(matches[i][1]); m != "" {
				return m
			}
		}
	}
	return ""
}

// ExtractModel inspects log lines and returns the most recently observed model name,
// or "unknown" if no model identifier can be determined.
// rawLines (if non-empty, e.g. for Claude Code JSONL before compact summarization) are checked
// alongside redactedLines so structured "model" fields are not lost during formatting.
func ExtractModel(rawLines, redactedLines []string) string {
	model := ""
	for _, line := range rawLines {
		if m := extractModelFromLine(line); m != "" {
			model = m
		}
	}
	for _, line := range redactedLines {
		if m := extractModelFromLine(line); m != "" {
			model = m
		}
	}
	if model == "" {
		return "unknown"
	}
	return model
}

// ParseTimestampFromLine tries to extract a timestamp from a single log line and
// returns it normalized to UTC. refTime supplies the year for glog-style timestamps.
// Anchored line-prefix formats (glog, logcat) are checked before body timestamps so
// embedded dates like "expiry=2026-12-08 12:10:20" never override the log entry time.
func ParseTimestampFromLine(line string, refTime time.Time) (time.Time, bool) {
	trimmed := strings.TrimSpace(line)
	if trimmed == "" {
		return time.Time{}, false
	}

	if m := reGlogTSLine.FindStringSubmatch(trimmed); len(m) > 3 {
		if ts, ok := parseMonthDayTime(m[1], m[2], m[3], refTime); ok {
			return ts, true
		}
	}

	if m := reLogcatTSLine.FindStringSubmatch(trimmed); len(m) > 3 {
		if ts, ok := parseMonthDayTime(m[1], m[2], m[3], refTime); ok {
			return ts, true
		}
	}

	if m := reRFC3339Line.FindStringSubmatch(trimmed); len(m) > 1 {
		if t, err := time.Parse(time.RFC3339Nano, m[1]); err == nil {
			return t.UTC(), true
		}
	}

	if m := reSpaceTSLine.FindStringSubmatch(trimmed); len(m) > 1 {
		raw := strings.ReplaceAll(m[1], "/", "-")
		for _, layout := range []string{
			"2006-01-02 15:04:05.999999999",
			"2006-01-02T15:04:05.999999999",
			"2006-01-02 15:04:05",
			"2006-01-02T15:04:05",
		} {
			if t, err := time.ParseInLocation(layout, raw, time.Local); err == nil {
				return t.UTC(), true
			}
		}
	}

	return time.Time{}, false
}

func parseMonthDayTime(monthStr, dayStr, timeStr string, refTime time.Time) (time.Time, bool) {
	month, err1 := strconv.Atoi(monthStr)
	day, err2 := strconv.Atoi(dayStr)
	if err1 != nil || err2 != nil || month < 1 || month > 12 || day < 1 || day > 31 {
		return time.Time{}, false
	}
	year := refTime.Year()
	if year == 0 {
		year = time.Now().Year()
	}
	if refTime.Month() == time.January && month == 12 {
		year--
	}
	composed := strconv.Itoa(year) + "-" + monthStr + "-" + dayStr + " " + timeStr
	for _, layout := range []string{
		"2006-01-02 15:04:05.999999999",
		"2006-01-02 15:04:05",
	} {
		if t, err := time.ParseInLocation(layout, composed, time.Local); err == nil {
			return t.UTC(), true
		}
	}
	return time.Time{}, false
}

// ExtractTimestamps returns the first and last parsed RFC3339 UTC timestamps across lines.
// Returns ("", "") if no parseable timestamps appear in lines.
func ExtractTimestamps(lines []string, refTime time.Time) (string, string) {
	var first, last time.Time
	found := false
	for _, line := range lines {
		ts, ok := ParseTimestampFromLine(line, refTime)
		if !ok {
			continue
		}
		if !found {
			first = ts
			last = ts
			found = true
		} else {
			last = ts
		}
	}
	if !found {
		return "", ""
	}
	return first.UTC().Format(time.RFC3339), last.UTC().Format(time.RFC3339)
}
