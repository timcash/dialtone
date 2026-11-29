package main

import (
	"bytes"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/timcash/dialtone/cli/internal/config"
)

func TestVersionAndHelp(t *testing.T) {
	var out, errBuf bytes.Buffer
	if code := Execute([]string{"help"}, &out, &errBuf); code != 0 {
		t.Fatalf("help exit=%d stderr=%s", code, errBuf.String())
	}
	if !strings.Contains(out.String(), "deploy") || !strings.Contains(out.String(), "code") {
		t.Fatalf("help missing commands: %s", out.String())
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

func TestDeployIsDryRunOnly(t *testing.T) {
	var out, errBuf bytes.Buffer
	if code := Execute([]string{"deploy", "--json"}, &out, &errBuf); code != 0 {
		t.Fatalf("deploy exit=%d stderr=%s", code, errBuf.String())
	}
	var plan deployPlan
	if err := json.Unmarshal(out.Bytes(), &plan); err != nil {
		t.Fatalf("unmarshal deploy plan: %v", err)
	}
	if !plan.DryRun || plan.RemoteChanges {
		t.Fatalf("deploy plan must be dry-run only: %+v", plan)
	}

	out.Reset()
	errBuf.Reset()
	if code := Execute([]string{"deploy", "--dry-run=false"}, &out, &errBuf); code == 0 {
		t.Fatal("expected deploy --dry-run=false to be rejected")
	}
}

func TestAuthCommand(t *testing.T) {
	var out, errBuf bytes.Buffer
	if code := Execute([]string{"auth", "--json"}, &out, &errBuf); code != 0 {
		t.Fatalf("auth exit=%d stderr=%s stdout=%s", code, errBuf.String(), out.String())
	}
	var report authReport
	if err := json.Unmarshal(out.Bytes(), &report); err != nil {
		t.Fatalf("unmarshal auth report: %v", err)
	}
	if !report.Ready || report.UsesGH || report.UsesUV || report.ProtocolVersion != 1 {
		t.Fatalf("unexpected auth report: %+v", report)
	}
}

func TestCodePackageAndServe(t *testing.T) {
	cfg, err := config.Load(".")
	if err != nil {
		t.Fatalf("load config: %v", err)
	}
	outArchive := filepath.Join(t.TempDir(), "code.tar.gz")
	var out, errBuf bytes.Buffer
	if code := Execute([]string{"code", "package", "--json", "--out", outArchive}, &out, &errBuf); code != 0 {
		t.Fatalf("code package exit=%d stderr=%s", code, errBuf.String())
	}
	var rep codePackageReport
	if err := json.Unmarshal(out.Bytes(), &rep); err != nil {
		t.Fatalf("unmarshal code report: %v", err)
	}
	if rep.FileCount == 0 || rep.Bytes == 0 || rep.Path != "/code" {
		t.Fatalf("unexpected code report: %+v", rep)
	}
	if _, err := os.Stat(outArchive + ".sha256"); err != nil {
		t.Fatalf("missing archive sha256: %v", err)
	}

	files, err := collectPublicSourceFiles(cfg.RepoRoot)
	if err != nil {
		t.Fatalf("collectPublicSourceFiles: %v", err)
	}
	srv := httptest.NewServer(newCodeHandler(cfg.RepoRoot, files))
	defer srv.Close()

	resp, err := http.Get(srv.URL + "/code?format=json")
	if err != nil {
		t.Fatalf("GET /code: %v", err)
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("GET /code status=%d", resp.StatusCode)
	}

	resp2, err := http.Get(srv.URL + "/code/Cargo.toml")
	if err != nil {
		t.Fatalf("GET /code/Cargo.toml: %v", err)
	}
	defer resp2.Body.Close()
	if resp2.StatusCode != http.StatusOK {
		t.Fatalf("GET /code/Cargo.toml status=%d", resp2.StatusCode)
	}

	resp3, err := http.Get(srv.URL + "/code/../.git/config")
	if err != nil {
		t.Fatalf("GET traversal: %v", err)
	}
	defer resp3.Body.Close()
	if resp3.StatusCode != http.StatusNotFound {
		t.Fatalf("expected 404 for traversal, got %d", resp3.StatusCode)
	}
}
