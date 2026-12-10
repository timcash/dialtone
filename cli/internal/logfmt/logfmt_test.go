package logfmt

import (
	"bytes"
	"regexp"
	"strings"
	"testing"
	"time"
)

var lineRE = regexp.MustCompile(`^\S+ (DEBUG|INFO|WARN|ERROR) [^\s:]+:[^\s:]+:\d+ .+$`)

func TestUnifiedLogFormatMatchesSpec(t *testing.T) {
	var buf bytes.Buffer
	Debug(&buf, "debug msg %d", 1)
	Info(&buf, "info\nmultiline")
	Warn(&buf, "warn msg")
	Error(&buf, "error msg")

	lines := strings.Split(strings.TrimSpace(buf.String()), "\n")
	if len(lines) != 4 {
		t.Fatalf("expected 4 lines, got %d: %q", len(lines), buf.String())
	}
	for i, line := range lines {
		if !lineRE.MatchString(line) {
			t.Fatalf("line %d did not match unified regex: %q", i+1, line)
		}
		fields := strings.SplitN(line, " ", 4)
		if _, err := time.Parse(time.RFC3339, fields[0]); err != nil {
			t.Fatalf("line %d invalid RFC3339 timestamp %q: %v", i+1, fields[0], err)
		}
		if !strings.Contains(fields[2], "cli/internal/logfmt/logfmt_test.go:TestUnifiedLogFormatMatchesSpec:") {
			t.Fatalf("line %d unexpected location %q", i+1, fields[2])
		}
	}
}
