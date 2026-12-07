package main

import (
	"bytes"
	"encoding/json"
	"strings"
	"testing"

	"github.com/timcash/dialtone/cli/internal/config"
)

func TestVersionAndHelp(t *testing.T) {
	var out, errBuf bytes.Buffer
	if code := Execute([]string{"help"}, &out, &errBuf); code != 0 {
		t.Fatalf("help exit=%d stderr=%s", code, errBuf.String())
	}
	help := out.String()
	for _, want := range []string{"build", "tag", "test", "dev", "doctor", "repair", "version", "help"} {
		if !strings.Contains(help, want) {
			t.Fatalf("help missing command %q:\n%s", want, help)
		}
	}
	for _, removed := range []string{"serve", "deploy", "code", "git", "api", "auth", "runtime"} {
		out.Reset()
		errBuf.Reset()
		if code := Execute([]string{removed}, &out, &errBuf); code == 0 {
			t.Fatalf("expected removed command %q to fail, stdout=%s", removed, out.String())
		}
	}

	out.Reset()
	errBuf.Reset()
	if code := Execute([]string{"version", "--json"}, &out, &errBuf); code != 0 {
		t.Fatalf("version exit=%d stderr=%s", code, errBuf.String())
	}
	var m config.Manifest
	if err := json.Unmarshal(out.Bytes(), &m); err != nil {
		t.Fatalf("unmarshal version json: %v", err)
	}
	if m.ProtocolVersion != 1 || m.RuntimeLanguage != "rust" {
		t.Fatalf("unexpected manifest: %+v", m)
	}
}
