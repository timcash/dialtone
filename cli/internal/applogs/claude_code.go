package applogs

import (
	"encoding/json"
	"fmt"
	"strings"
)

const (
	maxClaudeTextRunes = 200
	maxClaudeLineRunes = 250
)

// FormatClaudeJSONLLine formats a single Claude Code JSONL transcript line into
// a compact, redacted single-line summary: "<timestamp> [<type>] <text>".
// It never dumps raw JSON and keeps every line within ~250 characters.
func FormatClaudeJSONLLine(raw string) (string, bool) {
	trimmed := strings.TrimSpace(raw)
	if trimmed == "" {
		return "", false
	}

	var obj map[string]any
	if err := json.Unmarshal([]byte(trimmed), &obj); err != nil {
		return "[invalid-record] (unparseable jsonl line)", true
	}

	ts := extractTimestamp(obj)
	recType := extractRecordType(obj)
	text := extractRecordText(obj)

	text = collapseWhitespace(RedactText(text))
	text = truncateRunes(text, maxClaudeTextRunes)

	var line string
	switch {
	case ts != "" && text != "":
		line = fmt.Sprintf("%s [%s] %s", ts, recType, text)
	case ts != "":
		line = fmt.Sprintf("%s [%s]", ts, recType)
	case text != "":
		line = fmt.Sprintf("[%s] %s", recType, text)
	default:
		line = fmt.Sprintf("[%s]", recType)
	}

	line = truncateRunes(line, maxClaudeLineRunes)
	return line, true
}

func extractTimestamp(obj map[string]any) string {
	for _, k := range []string{"timestamp", "ts", "createdAt", "created_at", "time"} {
		if s := stringVal(obj[k]); s != "" {
			return compactTimestamp(s)
		}
	}
	if snap, ok := obj["snapshot"].(map[string]any); ok {
		if s := stringVal(snap["timestamp"]); s != "" {
			return compactTimestamp(s)
		}
	}
	return ""
}

func compactTimestamp(s string) string {
	s = strings.TrimSpace(s)
	// Strip fractional seconds if present for compactness (e.g., 2026-12-06T20:00:01.123Z -> 2026-12-06T20:00:01Z)
	if dot := strings.IndexByte(s, '.'); dot > 10 {
		if z := strings.IndexAny(s[dot:], "Z+-"); z >= 0 {
			s = s[:dot] + s[dot+z:]
		} else {
			s = s[:dot]
		}
	}
	return truncateRunes(s, 24)
}

func extractRecordType(obj map[string]any) string {
	recType := stringVal(obj["type"])
	if recType == "" {
		if msg, ok := obj["message"].(map[string]any); ok {
			recType = stringVal(msg["role"])
		}
	}
	if recType == "" {
		recType = "event"
	}
	if sub := stringVal(obj["subtype"]); sub != "" {
		recType = recType + ":" + sub
	}
	return truncateRunes(collapseWhitespace(recType), 28)
}

func extractRecordText(obj map[string]any) string {
	if msg, ok := obj["message"].(map[string]any); ok {
		if s := extractContentField(msg["content"]); s != "" {
			return s
		}
		if s := stringVal(msg["text"]); s != "" {
			return s
		}
	}
	for _, k := range []string{"summary", "content", "text", "error", "message"} {
		if s := extractContentField(obj[k]); s != "" {
			return s
		}
	}
	if data, ok := obj["data"].(map[string]any); ok {
		for _, k := range []string{"message", "text", "content", "type", "hookName", "command"} {
			if s := extractContentField(data[k]); s != "" {
				return s
			}
		}
	}
	if toolUse, ok := obj["toolUseResult"].(map[string]any); ok {
		if s := stringVal(toolUse["stdout"]); s != "" {
			return s
		}
		if s := stringVal(toolUse["stderr"]); s != "" {
			return s
		}
	}
	return ""
}

func extractContentField(v any) string {
	switch val := v.(type) {
	case string:
		return val
	case []any:
		var parts []string
		for _, item := range val {
			m, ok := item.(map[string]any)
			if !ok {
				if s := stringVal(item); s != "" {
					parts = append(parts, s)
				}
				continue
			}
			blockType := stringVal(m["type"])
			switch blockType {
			case "text":
				if t := stringVal(m["text"]); t != "" {
					parts = append(parts, t)
				}
			case "thinking":
				if t := stringVal(m["thinking"]); t != "" {
					parts = append(parts, "thinking: "+t)
				}
			case "tool_use":
				name := stringVal(m["name"])
				if name != "" {
					parts = append(parts, "tool_use("+name+")")
				}
			case "tool_result":
				if c := extractContentField(m["content"]); c != "" {
					parts = append(parts, "tool_result: "+c)
				} else {
					parts = append(parts, "tool_result")
				}
			default:
				if t := stringVal(m["text"]); t != "" {
					parts = append(parts, t)
				} else if c := stringVal(m["content"]); c != "" {
					parts = append(parts, c)
				}
			}
		}
		return strings.Join(parts, " | ")
	}
	return ""
}

func stringVal(v any) string {
	s, ok := v.(string)
	if !ok {
		return ""
	}
	return strings.TrimSpace(s)
}

func collapseWhitespace(s string) string {
	return strings.Join(strings.Fields(s), " ")
}

func truncateRunes(s string, max int) string {
	if max <= 0 {
		return ""
	}
	runes := []rune(s)
	if len(runes) <= max {
		return s
	}
	if max <= 3 {
		return string(runes[:max])
	}
	return string(runes[:max-3]) + "..."
}
