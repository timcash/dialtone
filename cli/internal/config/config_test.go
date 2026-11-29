package config

import (
	"os"
	"path/filepath"
	"testing"
)

func TestLoadFromRepoRoot(t *testing.T) {
	cfg, err := Load(".")
	if err != nil {
		t.Fatalf("Load repo config: %v", err)
	}
	if cfg.Manifest.Name != "dialtone" {
		t.Fatalf("expected name dialtone, got %q", cfg.Manifest.Name)
	}
	if cfg.Manifest.RuntimeLanguage != "rust" {
		t.Fatalf("expected runtime_language rust, got %q", cfg.Manifest.RuntimeLanguage)
	}
	if cfg.Manifest.ProtocolVersion != 1 {
		t.Fatalf("expected protocol_version 1, got %d", cfg.Manifest.ProtocolVersion)
	}
	if cfg.DistDir() != filepath.Join(cfg.RepoRoot, "dist") {
		t.Fatalf("unexpected dist dir: %s", cfg.DistDir())
	}
	if cfg.LogsDir() != filepath.Join(cfg.RepoRoot, "logs") {
		t.Fatalf("unexpected logs dir: %s", cfg.LogsDir())
	}
}

func TestManifestValidationRejectsBadProtocol(t *testing.T) {
	tmp := t.TempDir()
	bad := `{"name":"dialtone","runtime_language":"rust","runtime_path":".","cli_version":"0.1.0","runtime_version":"0.6.0","protocol_version":2}`
	if err := os.WriteFile(filepath.Join(tmp, ManifestFileName), []byte(bad), 0o644); err != nil {
		t.Fatal(err)
	}
	if _, err := LoadFromRoot(tmp); err == nil {
		t.Fatal("expected error for protocol_version != 1")
	}
}
