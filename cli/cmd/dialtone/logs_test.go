package main

import (
	"bytes"
	"strings"
	"testing"
)

func TestCLILogsHelpAndUnknownApp(t *testing.T) {
	var out, errBuf bytes.Buffer
	if code := Execute([]string{"logs", "--help"}, &out, &errBuf); code != 0 {
		t.Fatalf("logs --help exit=%d stderr=%s", code, errBuf.String())
	}
	if !strings.Contains(out.String(), "dialtone logs") || !strings.Contains(out.String(), "claude-code") {
		t.Fatalf("logs --help missing expected text:\n%s", out.String())
	}

	out.Reset()
	errBuf.Reset()
	if code := Execute([]string{"logs", "does-not-exist"}, &out, &errBuf); code == 0 {
		t.Fatalf("expected non-zero exit for unknown app")
	}
	if !strings.Contains(errBuf.String(), "Valid apps:") {
		t.Fatalf("expected valid apps list in stderr:\n%s", errBuf.String())
	}
}
