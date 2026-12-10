package logfmt

import (
	"fmt"
	"io"
	"path/filepath"
	"runtime"
	"strings"
	"time"
)

// Format formats one Dialtone log line in the unified format:
// <timestamp RFC3339 with local offset> <LEVEL> <code file path>:<parent function name>:<line number> <message>
func Format(level string, skip int, msg string) string {
	return FormatAt(time.Now(), level, skip+1, msg)
}

// FormatAt formats one Dialtone log line using an explicit timestamp (converted to local timezone).
func FormatAt(ts time.Time, level string, skip int, msg string) string {
	tsStr := ts.Local().Format(time.RFC3339)
	lvl := NormalizeLevel(level)
	filePath, fnName, lineNo := CallerLocation(skip + 1)
	cleanMsg := sanitizeMessage(msg)
	return fmt.Sprintf("%s %s %s:%s:%d %s", tsStr, lvl, filePath, fnName, lineNo, cleanMsg)
}

// Debug writes one unified DEBUG log line to w.
func Debug(w io.Writer, format string, args ...any) {
	_, _ = fmt.Fprintln(w, Format("DEBUG", 2, fmt.Sprintf(format, args...)))
}

// Info writes one unified INFO log line to w.
func Info(w io.Writer, format string, args ...any) {
	_, _ = fmt.Fprintln(w, Format("INFO", 2, fmt.Sprintf(format, args...)))
}

// Warn writes one unified WARN log line to w.
func Warn(w io.Writer, format string, args ...any) {
	_, _ = fmt.Fprintln(w, Format("WARN", 2, fmt.Sprintf(format, args...)))
}

// Error writes one unified ERROR log line to w.
func Error(w io.Writer, format string, args ...any) {
	_, _ = fmt.Fprintln(w, Format("ERROR", 2, fmt.Sprintf(format, args...)))
}

// NormalizeLevel returns one of DEBUG, INFO, WARN, ERROR.
func NormalizeLevel(level string) string {
	switch strings.ToUpper(strings.TrimSpace(level)) {
	case "DEBUG", "TRACE":
		return "DEBUG"
	case "WARN", "WARNING":
		return "WARN"
	case "ERROR", "ERR", "FATAL":
		return "ERROR"
	default:
		return "INFO"
	}
}

// CallerLocation returns a colon-free repo-relative file path, parent function name, and line number.
func CallerLocation(skip int) (string, string, int) {
	pc, file, line, ok := runtime.Caller(skip)
	if !ok {
		return "unknown.go", "unknown", 0
	}
	rel := NormalizeFilePath(file)
	fnName := "unknown"
	if fn := runtime.FuncForPC(pc); fn != nil {
		fnName = ExtractFuncName(fn.Name())
	}
	return rel, fnName, line
}

// NormalizeFilePath turns an absolute source path into a colon-free, space-free relative path.
func NormalizeFilePath(file string) string {
	s := filepath.ToSlash(file)
	for _, anchor := range []string{"/cli/", "/src/", "/tests/"} {
		if idx := strings.LastIndex(s, anchor); idx >= 0 {
			s = s[idx+1:]
			break
		}
	}
	if strings.Contains(s, ":") {
		if len(s) >= 3 && s[1] == ':' && s[2] == '/' {
			s = s[3:]
		}
		s = strings.ReplaceAll(s, ":", "_")
	}
	s = strings.ReplaceAll(s, " ", "_")
	if s == "" {
		return "unknown.go"
	}
	return s
}

// ExtractFuncName returns a clean, colon-free parent function name from a Go runtime func name.
func ExtractFuncName(raw string) string {
	s := raw
	if idx := strings.LastIndex(s, "/"); idx >= 0 {
		s = s[idx+1:]
	}
	if idx := strings.Index(s, "."); idx >= 0 {
		s = s[idx+1:]
	}
	for {
		idx := strings.LastIndex(s, ".func")
		if idx <= 0 {
			break
		}
		tail := s[idx+5:]
		allDigits := len(tail) > 0
		for _, r := range tail {
			if (r < '0' || r > '9') && r != '.' {
				allDigits = false
				break
			}
		}
		if !allDigits {
			break
		}
		s = s[:idx]
	}
	s = strings.NewReplacer("(*", "", ")", "", ":", "_", " ", "_").Replace(s)
	if s == "" {
		return "unknown"
	}
	return s
}

func sanitizeMessage(msg string) string {
	s := strings.ReplaceAll(msg, "\r\n", " ")
	s = strings.ReplaceAll(s, "\n", " ")
	s = strings.ReplaceAll(s, "\r", " ")
	s = strings.TrimSpace(s)
	if s == "" {
		return "-"
	}
	return s
}
