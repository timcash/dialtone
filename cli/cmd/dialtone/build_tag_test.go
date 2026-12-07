package main

import (
	"bytes"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"

	"github.com/timcash/dialtone/cli/internal/release"
)

func writeLocalAgentStub(t *testing.T) string {
	t.Helper()
	dir := t.TempDir()
	if err := os.WriteFile(filepath.Join(dir, "go.mod"), []byte("module github.com/timcash/dialtone-agent\n\ngo 1.22\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	mainSrc := "package main\n\nimport \"fmt\"\n\nfunc main() { fmt.Println(\"stub-agent\") }\n"
	if err := os.WriteFile(filepath.Join(dir, "main.go"), []byte(mainSrc), 0o644); err != nil {
		t.Fatal(err)
	}
	return dir
}

func TestBuildAndTagHelp(t *testing.T) {
	for _, cmd := range []string{"build", "tag"} {
		var out, errBuf bytes.Buffer
		if code := Execute([]string{cmd, "--help"}, &out, &errBuf); code != 0 {
			t.Fatalf("%s --help exit=%d stderr=%s", cmd, code, errBuf.String())
		}
		if !strings.Contains(out.String(), "Usage:") || !strings.Contains(out.String(), "Examples:") {
			t.Fatalf("%s --help missing Usage/Examples:\n%s", cmd, out.String())
		}
	}
}

func TestBuildSingleAndAllTargetsCLI(t *testing.T) {
	agentDir := writeLocalAgentStub(t)
	host := release.HostPlatform()

	// Single target: logs (with flags after positional arg).
	outDir1 := filepath.Join(t.TempDir(), "dist-single")
	var out, errBuf bytes.Buffer
	if code := Execute([]string{"build", "logs", "--out", outDir1, "--json"}, &out, &errBuf); code != 0 {
		t.Fatalf("build logs exit=%d stderr=%s stdout=%s", code, errBuf.String(), out.String())
	}
	var rep1 buildReport
	if err := json.Unmarshal(out.Bytes(), &rep1); err != nil {
		t.Fatalf("unmarshal single build report: %v\nraw: %s", err, out.String())
	}
	wantLogsAsset := fmt.Sprintf("dialtone-logs-%s-%s%s", host.GOOS, host.GOARCH, host.ExeSuffix())
	if rep1.Schema != "dialtone.build.v2" || rep1.OS != runtime.GOOS || rep1.Arch != runtime.GOARCH {
		t.Fatalf("unexpected build report header: %+v", rep1)
	}
	if len(rep1.Artifacts) != 1 || rep1.Artifacts[0].Name != wantLogsAsset {
		t.Fatalf("expected single artifact %s, got %+v", wantLogsAsset, rep1.Artifacts)
	}
	if _, err := os.Stat(filepath.Join(outDir1, wantLogsAsset+".sha256")); err != nil {
		t.Fatalf("missing .sha256 for %s: %v", wantLogsAsset, err)
	}

	// All three targets (default when no target arg is passed).
	outDirAll := filepath.Join(t.TempDir(), "dist-all")
	out.Reset()
	errBuf.Reset()
	if code := Execute([]string{"build", "--agent-dir", agentDir, "--out", outDirAll, "--json"}, &out, &errBuf); code != 0 {
		t.Fatalf("build all exit=%d stderr=%s stdout=%s", code, errBuf.String(), out.String())
	}
	var repAll buildReport
	if err := json.Unmarshal(out.Bytes(), &repAll); err != nil {
		t.Fatalf("unmarshal all build report: %v\nraw: %s", err, out.String())
	}
	if len(repAll.Artifacts) != 3 {
		t.Fatalf("expected 3 host artifacts, got %d: %+v", len(repAll.Artifacts), repAll.Artifacts)
	}
	wantNames := []string{
		fmt.Sprintf("dialtone-cli-%s-%s%s", host.GOOS, host.GOARCH, host.ExeSuffix()),
		fmt.Sprintf("dialtone-logs-%s-%s%s", host.GOOS, host.GOARCH, host.ExeSuffix()),
		fmt.Sprintf("dialtone-agent-%s-%s%s", host.GOOS, host.GOARCH, host.ExeSuffix()),
	}
	for i, want := range wantNames {
		if repAll.Artifacts[i].Name != want {
			t.Fatalf("artifact[%d].Name = %q, want %q", i, repAll.Artifacts[i].Name, want)
		}
		if _, err := os.Stat(filepath.Join(outDirAll, want)); err != nil {
			t.Fatalf("missing built binary %s: %v", want, err)
		}
		if _, err := os.Stat(filepath.Join(outDirAll, want+".sha256")); err != nil {
			t.Fatalf("missing sha256 for %s: %v", want, err)
		}
	}
	if _, err := os.Stat(filepath.Join(outDirAll, "build-manifest.json")); err != nil {
		t.Fatalf("missing build-manifest.json: %v", err)
	}
}

func TestTagDryRunCLI(t *testing.T) {
	agentDir := writeLocalAgentStub(t)
	outDir := filepath.Join(t.TempDir(), "release-dryrun")

	var out, errBuf bytes.Buffer
	args := []string{
		"tag", "v0.99.0",
		"--dry-run",
		"--agent-dir", agentDir,
		"--out", outDir,
		"--json",
	}
	if code := Execute(args, &out, &errBuf); code != 0 {
		t.Fatalf("tag --dry-run exit=%d stderr=%s stdout=%s", code, errBuf.String(), out.String())
	}

	var rep release.TagReport
	if err := json.Unmarshal(out.Bytes(), &rep); err != nil {
		t.Fatalf("unmarshal tag report: %v\nraw: %s", err, out.String())
	}
	if !rep.DryRun || rep.Version != "v0.99.0" || rep.TagCreated || rep.TagPushed || rep.ReleaseCreated {
		t.Fatalf("unexpected tag dry-run report: %+v", rep)
	}
	if len(rep.Targets) != 3 || len(rep.Platforms) != 4 {
		t.Fatalf("expected 3 targets and 4 platforms, got targets=%v platforms=%v", rep.Targets, rep.Platforms)
	}
	if len(rep.Assets) != 25 {
		t.Fatalf("expected 25 assets (12 binaries + 12 sha256 + checksums.txt), got %d", len(rep.Assets))
	}
	for _, a := range rep.Assets {
		if a.Uploaded {
			t.Fatalf("dry-run asset %s should not be uploaded", a.Name)
		}
	}
	if _, err := os.Stat(filepath.Join(outDir, release.ChecksumsFileName)); err != nil {
		t.Fatalf("missing checksums.txt in %s: %v", outDir, err)
	}
}

func TestTagErrorPathsCLI(t *testing.T) {
	// Missing version.
	var out, errBuf bytes.Buffer
	if code := Execute([]string{"tag"}, &out, &errBuf); code == 0 {
		t.Fatal("expected non-zero exit when tag has no version")
	}

	// Missing token when not --dry-run.
	t.Setenv("GITHUB_TOKEN", "")
	t.Setenv("GH_TOKEN", "")
	out.Reset()
	errBuf.Reset()
	if code := Execute([]string{"tag", "v0.99.0", "--targets", "logs", "--platforms", "linux/amd64"}, &out, &errBuf); code == 0 {
		t.Fatal("expected non-zero exit when GITHUB_TOKEN is missing without --dry-run")
	}
	if !strings.Contains(errBuf.String(), "GITHUB_TOKEN") {
		t.Fatalf("expected GITHUB_TOKEN hint in stderr, got: %s", errBuf.String())
	}
}
