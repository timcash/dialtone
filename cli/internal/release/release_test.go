package release

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strings"
	"sync"
	"testing"
)

func TestResolveTargets(t *testing.T) {
	all, err := ResolveTargets(nil)
	if err != nil {
		t.Fatalf("ResolveTargets(nil): %v", err)
	}
	wantAll := []string{"dialtone", "logs", "dialtone-agent"}
	gotAll := targetNames(all)
	if !reflect.DeepEqual(gotAll, wantAll) {
		t.Fatalf("ResolveTargets(nil) = %v, want %v", gotAll, wantAll)
	}

	explicitAll, err := ResolveTargets([]string{"all"})
	if err != nil {
		t.Fatalf("ResolveTargets(all): %v", err)
	}
	if !reflect.DeepEqual(targetNames(explicitAll), wantAll) {
		t.Fatalf("ResolveTargets(all) = %v, want %v", targetNames(explicitAll), wantAll)
	}

	aliases, err := ResolveTargets([]string{"dialtone-cli,dialtone-logs", "agent", "logs"})
	if err != nil {
		t.Fatalf("ResolveTargets(aliases): %v", err)
	}
	if !reflect.DeepEqual(targetNames(aliases), wantAll) {
		t.Fatalf("ResolveTargets(aliases) = %v, want %v", targetNames(aliases), wantAll)
	}

	single, err := ResolveTargets([]string{"logs"})
	if err != nil {
		t.Fatalf("ResolveTargets(logs): %v", err)
	}
	if !reflect.DeepEqual(targetNames(single), []string{"logs"}) {
		t.Fatalf("ResolveTargets(logs) = %v, want [logs]", targetNames(single))
	}

	if _, err := ResolveTargets([]string{"nonexistent"}); err == nil {
		t.Fatal("expected error for unknown build target")
	}
}

func TestParsePlatformsAndDefaultMatrix(t *testing.T) {
	defaults, err := ParsePlatforms("")
	if err != nil {
		t.Fatalf("ParsePlatforms empty: %v", err)
	}
	want := []string{"linux/amd64", "linux/arm64", "darwin/arm64", "darwin/amd64"}
	var got []string
	for _, p := range defaults {
		got = append(got, p.String())
	}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("default platforms = %v, want %v", got, want)
	}

	custom, err := ParsePlatforms("linux/amd64, darwin/arm64, linux/amd64")
	if err != nil {
		t.Fatalf("ParsePlatforms custom: %v", err)
	}
	if len(custom) != 2 || custom[0].String() != "linux/amd64" || custom[1].String() != "darwin/arm64" {
		t.Fatalf("unexpected custom platforms: %+v", custom)
	}

	for _, bad := range []string{"linux", "linux/", "/amd64", "linux/amd64/extra", "linux/bad-arch"} {
		if _, err := ParsePlatforms(bad); err == nil {
			t.Fatalf("expected error for invalid platform %q", bad)
		}
	}
}

func TestAssetNamingAndPlanMatrix(t *testing.T) {
	targets := AllTargets()
	platforms := DefaultReleasePlatforms
	planned := PlanAssets(targets, platforms)

	if len(planned) != 12 {
		t.Fatalf("expected 12 planned assets (3 targets x 4 platforms), got %d", len(planned))
	}

	expectedNames := []string{
		"dialtone-cli-linux-amd64",
		"dialtone-cli-linux-arm64",
		"dialtone-cli-darwin-arm64",
		"dialtone-cli-darwin-amd64",
		"dialtone-logs-linux-amd64",
		"dialtone-logs-linux-arm64",
		"dialtone-logs-darwin-arm64",
		"dialtone-logs-darwin-amd64",
		"dialtone-agent-linux-amd64",
		"dialtone-agent-linux-arm64",
		"dialtone-agent-darwin-arm64",
		"dialtone-agent-darwin-amd64",
	}
	for i, want := range expectedNames {
		if planned[i].AssetName != want {
			t.Fatalf("planned[%d].AssetName = %q, want %q", i, planned[i].AssetName, want)
		}
		if planned[i].ChecksumName != want+".sha256" {
			t.Fatalf("planned[%d].ChecksumName = %q, want %q", i, planned[i].ChecksumName, want+".sha256")
		}
	}

	winAsset := AssetName(targets[0], Platform{GOOS: "windows", GOARCH: "amd64"})
	if winAsset != "dialtone-cli-windows-amd64.exe" {
		t.Fatalf("windows asset = %q, want dialtone-cli-windows-amd64.exe", winAsset)
	}
}

func TestValidateVersionTag(t *testing.T) {
	cases := []struct {
		in      string
		want    string
		pre     bool
		wantErr bool
	}{
		{"v0.7.0", "v0.7.0", false, false},
		{"0.7.0", "v0.7.0", false, false},
		{"v1.2.3-rc.1", "v1.2.3-rc.1", true, false},
		{"", "", false, true},
		{"v1.2", "", false, true},
		{"v0.7.0 bad", "", false, true},
		{"../v0.7.0", "", false, true},
	}
	for _, tc := range cases {
		got, err := ValidateVersionTag(tc.in)
		if tc.wantErr {
			if err == nil {
				t.Fatalf("ValidateVersionTag(%q) expected error, got %q", tc.in, got)
			}
			continue
		}
		if err != nil {
			t.Fatalf("ValidateVersionTag(%q) unexpected error: %v", tc.in, err)
		}
		if got != tc.want {
			t.Fatalf("ValidateVersionTag(%q) = %q, want %q", tc.in, got, tc.want)
		}
		if IsPrereleaseVersion(got) != tc.pre {
			t.Fatalf("IsPrereleaseVersion(%q) = %v, want %v", got, IsPrereleaseVersion(got), tc.pre)
		}
	}
}

func TestParseGitHubRepoAndCredentialScrubbing(t *testing.T) {
	cases := []struct {
		in    string
		owner string
		repo  string
	}{
		{"timcash/dialtone", "timcash", "dialtone"},
		{"https://github.com/timcash/dialtone.git", "timcash", "dialtone"},
		{"https://x-access-token:super-secret-tok@github.com/timcash/dialtone", "timcash", "dialtone"},
		{"git@github.com:timcash/dialtone.git", "timcash", "dialtone"},
		{"ssh://git@github.com/timcash/dialtone.git", "timcash", "dialtone"},
	}
	for _, tc := range cases {
		owner, repo, err := ParseGitHubRepo(tc.in)
		if err != nil {
			t.Fatalf("ParseGitHubRepo(%q): %v", tc.in, err)
		}
		if owner != tc.owner || repo != tc.repo {
			t.Fatalf("ParseGitHubRepo(%q) = %s/%s, want %s/%s", tc.in, owner, repo, tc.owner, tc.repo)
		}
	}

	_, _, err := ParseGitHubRepo("https://x-access-token:LEAKED_TOKEN_XYZ@github.com/only-one-part")
	if err == nil {
		t.Fatal("expected error for malformed remote URL")
	}
	if strings.Contains(err.Error(), "LEAKED_TOKEN_XYZ") {
		t.Fatalf("error leaked URL credentials: %v", err)
	}
}

func TestResolveAgentSourceLocalAndGitPinnedRef(t *testing.T) {
	ctx := context.Background()

	// 1. Local directory mode.
	localDir := writeStubAgentModule(t, "v-local")
	localInfo, err := ResolveAgentSource(ctx, AgentSourceOptions{LocalDir: localDir}, nil)
	if err != nil {
		t.Fatalf("ResolveAgentSource(local): %v", err)
	}
	if localInfo.Mode != "local" || localInfo.Dir != localDir {
		t.Fatalf("unexpected local AgentSourceInfo: %+v", localInfo)
	}

	// Missing go.mod must fail.
	if _, err := ResolveAgentSource(ctx, AgentSourceOptions{LocalDir: t.TempDir()}, nil); err == nil {
		t.Fatal("expected error for local dir without go.mod")
	}

	// 2. Git repo mode with pinned commit SHA + cache reuse + ref switch.
	srcRepo := writeStubAgentModule(t, "v1")
	runGit(t, srcRepo, "init", "-q")
	runGit(t, srcRepo, "config", "user.email", "test@example.com")
	runGit(t, srcRepo, "config", "user.name", "Test User")
	runGit(t, srcRepo, "add", ".")
	runGit(t, srcRepo, "commit", "-q", "-m", "v1")
	sha1 := strings.TrimSpace(runGit(t, srcRepo, "rev-parse", "HEAD"))

	if err := os.WriteFile(filepath.Join(srcRepo, "main.go"), []byte(stubAgentMain("v2")), 0o644); err != nil {
		t.Fatal(err)
	}
	runGit(t, srcRepo, "add", ".")
	runGit(t, srcRepo, "commit", "-q", "-m", "v2")
	sha2 := strings.TrimSpace(runGit(t, srcRepo, "rev-parse", "HEAD"))

	cacheDir := filepath.Join(t.TempDir(), "agent-cache")
	var logBuf bytes.Buffer
	info1, err := ResolveAgentSource(ctx, AgentSourceOptions{
		RepoURL:  srcRepo,
		Ref:      sha1,
		CacheDir: cacheDir,
	}, &logBuf)
	if err != nil {
		t.Fatalf("ResolveAgentSource(sha1): %v", err)
	}
	if info1.Mode != "git" || info1.Commit != sha1 {
		t.Fatalf("unexpected git info1: %+v (want commit %s)", info1, sha1)
	}
	data1, _ := os.ReadFile(filepath.Join(info1.Dir, "main.go"))
	if !strings.Contains(string(data1), `"v1"`) {
		t.Fatalf("expected v1 source at sha1, got:\n%s", string(data1))
	}

	// Second call with same pinned SHA should reuse cache.
	logBuf.Reset()
	infoCached, err := ResolveAgentSource(ctx, AgentSourceOptions{
		RepoURL:  srcRepo,
		Ref:      sha1,
		CacheDir: cacheDir,
	}, &logBuf)
	if err != nil {
		t.Fatalf("ResolveAgentSource(cached sha1): %v", err)
	}
	if infoCached.Commit != sha1 || !strings.Contains(logBuf.String(), "Using cached") {
		t.Fatalf("expected cached reuse for %s, got info=%+v log=%q", sha1, infoCached, logBuf.String())
	}

	// Switching to sha2 should update the checkout.
	info2, err := ResolveAgentSource(ctx, AgentSourceOptions{
		RepoURL:  srcRepo,
		Ref:      sha2,
		CacheDir: cacheDir,
	}, nil)
	if err != nil {
		t.Fatalf("ResolveAgentSource(sha2): %v", err)
	}
	if info2.Commit != sha2 {
		t.Fatalf("expected commit %s, got %+v", sha2, info2)
	}
	data2, _ := os.ReadFile(filepath.Join(info2.Dir, "main.go"))
	if !strings.Contains(string(data2), `"v2"`) {
		t.Fatalf("expected v2 source at sha2, got:\n%s", string(data2))
	}
}

func TestBuildMatrixCrossPlatform(t *testing.T) {
	ctx := context.Background()
	repoRoot, cliDir := findRepoPaths(t)
	agentDir := writeStubAgentModule(t, "test-agent")
	outDir := filepath.Join(t.TempDir(), "dist")

	res, err := BuildMatrix(ctx, BuildOptions{
		RepoRoot:           repoRoot,
		CLIDir:             cliDir,
		OutDir:             outDir,
		Targets:            AllTargets(),
		Platforms:          DefaultReleasePlatforms,
		AgentSource:        AgentSourceOptions{LocalDir: agentDir},
		WriteChecksumsFile: true,
	})
	if err != nil {
		t.Fatalf("BuildMatrix: %v", err)
	}

	if len(res.Artifacts) != 12 {
		t.Fatalf("expected 12 artifacts, got %d", len(res.Artifacts))
	}
	if res.AgentSource == nil || res.AgentSource.Dir != agentDir {
		t.Fatalf("unexpected AgentSource: %+v", res.AgentSource)
	}

	for _, a := range res.Artifacts {
		raw, err := os.ReadFile(a.Path)
		if err != nil {
			t.Fatalf("read built binary %s: %v", a.Path, err)
		}
		if int64(len(raw)) != a.Bytes || len(raw) == 0 {
			t.Fatalf("unexpected binary size for %s: file=%d artifact=%d", a.Name, len(raw), a.Bytes)
		}
		verifyExecutableMagic(t, a.GOOS, raw, a.Name)

		sum := sha256.Sum256(raw)
		wantHex := hex.EncodeToString(sum[:])
		if a.SHA256 != wantHex {
			t.Fatalf("sha256 mismatch for %s: got %s want %s", a.Name, a.SHA256, wantHex)
		}
		shaFile, err := os.ReadFile(a.SHA256Path)
		if err != nil {
			t.Fatalf("read %s: %v", a.SHA256Path, err)
		}
		wantLine := fmt.Sprintf("%s  %s\n", wantHex, a.Name)
		if string(shaFile) != wantLine {
			t.Fatalf("sha256 file %s = %q, want %q", a.SHA256Path, string(shaFile), wantLine)
		}
	}

	sumsBytes, err := os.ReadFile(res.ChecksumsFile)
	if err != nil {
		t.Fatalf("read checksums.txt: %v", err)
	}
	lines := strings.Split(strings.TrimSpace(string(sumsBytes)), "\n")
	if len(lines) != 12 {
		t.Fatalf("expected 12 lines in checksums.txt, got %d:\n%s", len(lines), string(sumsBytes))
	}
}

func TestRunTagDryRunDoesNotTagOrCallGitHub(t *testing.T) {
	ctx := context.Background()
	_, cliDir := findRepoPaths(t)
	agentDir := writeStubAgentModule(t, "dryrun-agent")
	gitRepo := initTempGitRepo(t, "")

	apiCalled := false
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		apiCalled = true
		http.Error(w, "must not be called in dry-run", http.StatusInternalServerError)
	}))
	defer srv.Close()

	outDir := filepath.Join(t.TempDir(), "release-dry")
	report, err := RunTag(ctx, TagOptions{
		RepoRoot:      gitRepo,
		CLIDir:        cliDir,
		Version:       "v0.99.0",
		OutDir:        outDir,
		Targets:       AllTargets(),
		Platforms:     DefaultReleasePlatforms,
		AgentSource:   AgentSourceOptions{LocalDir: agentDir},
		GitHubRepo:    "timcash/dialtone",
		DryRun:        true,
		Token:         "",
		APIBaseURL:    srv.URL,
		UploadBaseURL: srv.URL,
	})
	if err != nil {
		t.Fatalf("RunTag(--dry-run): %v", err)
	}

	if apiCalled {
		t.Fatal("GitHub API must never be called during --dry-run")
	}
	if !report.DryRun || report.TagCreated || report.TagPushed || report.ReleaseCreated {
		t.Fatalf("unexpected dry-run report flags: %+v", report)
	}
	// 12 binaries + 12 .sha256 + 1 checksums.txt = 25 assets.
	if len(report.Assets) != 25 {
		t.Fatalf("expected 25 listed assets in dry-run, got %d", len(report.Assets))
	}
	for _, a := range report.Assets {
		if a.Uploaded {
			t.Fatalf("asset %s must not be marked uploaded in dry-run", a.Name)
		}
		if _, err := os.Stat(a.Path); err != nil {
			t.Fatalf("expected built asset %s on disk: %v", a.Path, err)
		}
	}

	// Verify no git tag was created in the temp repo.
	tagsOut := strings.TrimSpace(runGit(t, gitRepo, "tag", "-l"))
	if tagsOut != "" {
		t.Fatalf("dry-run must not create git tags, found: %q", tagsOut)
	}
}

func TestRunTagLiveFlowAgainstMockGitHub(t *testing.T) {
	ctx := context.Background()
	_, cliDir := findRepoPaths(t)
	agentDir := writeStubAgentModule(t, "release-agent")

	bareRemote := t.TempDir()
	runGit(t, bareRemote, "init", "--bare", "-q")
	gitRepo := initTempGitRepo(t, bareRemote)

	const secretToken = "ghp_SUPER_SECRET_TEST_TOKEN_NEVER_PRINT_987654"

	// Mock GitHub Releases API server.
	var mu sync.Mutex
	var rel *Release
	nextAssetID := int64(100)
	deletedIDs := map[int64]bool{}
	uploadedData := map[string][]byte{}

	var srv *httptest.Server
	srv = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != "Bearer "+secretToken {
			http.Error(w, `{"message":"bad credentials"}`, http.StatusUnauthorized)
			return
		}
		mu.Lock()
		defer mu.Unlock()

		switch {
		case r.Method == http.MethodGet && r.URL.Path == "/repos/timcash/dialtone/releases/tags/v0.99.1":
			if rel == nil {
				http.Error(w, `{"message":"Not Found"}`, http.StatusNotFound)
				return
			}
			_ = json.NewEncoder(w).Encode(rel)

		case r.Method == http.MethodPost && r.URL.Path == "/repos/timcash/dialtone/releases":
			var req CreateReleaseRequest
			if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
				http.Error(w, err.Error(), http.StatusBadRequest)
				return
			}
			rel = &Release{
				ID:         42,
				TagName:    req.TagName,
				Name:       req.Name,
				HTMLURL:    "https://github.com/timcash/dialtone/releases/tag/" + req.TagName,
				UploadURL:  srv.URL + "/uploads/repos/timcash/dialtone/releases/42/assets{?name,label}",
				Draft:      req.Draft,
				Prerelease: req.Prerelease,
			}
			w.WriteHeader(http.StatusCreated)
			_ = json.NewEncoder(w).Encode(rel)

		case r.Method == http.MethodDelete && strings.HasPrefix(r.URL.Path, "/repos/timcash/dialtone/releases/assets/"):
			var id int64
			_, _ = fmt.Sscanf(filepath.Base(r.URL.Path), "%d", &id)
			deletedIDs[id] = true
			if rel != nil {
				kept := rel.Assets[:0]
				for _, a := range rel.Assets {
					if a.ID != id {
						kept = append(kept, a)
					}
				}
				rel.Assets = kept
			}
			w.WriteHeader(http.StatusNoContent)

		case r.Method == http.MethodPost && r.URL.Path == "/uploads/repos/timcash/dialtone/releases/42/assets":
			name := r.URL.Query().Get("name")
			data, err := io.ReadAll(r.Body)
			if err != nil {
				http.Error(w, err.Error(), http.StatusInternalServerError)
				return
			}
			nextAssetID++
			asset := ReleaseAsset{
				ID:                 nextAssetID,
				Name:               name,
				BrowserDownloadURL: "https://github.com/timcash/dialtone/releases/download/v0.99.1/" + name,
			}
			uploadedData[name] = data
			if rel != nil {
				rel.Assets = append(rel.Assets, asset)
			}
			w.WriteHeader(http.StatusCreated)
			_ = json.NewEncoder(w).Encode(asset)

		default:
			http.Error(w, "unexpected route: "+r.Method+" "+r.URL.Path, http.StatusNotFound)
		}
	}))
	defer srv.Close()

	// Missing token must fail fast without creating a git tag.
	_, err := RunTag(ctx, TagOptions{
		RepoRoot:      gitRepo,
		CLIDir:        cliDir,
		Version:       "v0.99.1",
		Targets:       []Target{AllTargets()[1]},
		Platforms:     []Platform{{GOOS: "linux", GOARCH: "amd64"}},
		GitHubRepo:    "timcash/dialtone",
		Token:         "",
		APIBaseURL:    srv.URL,
		UploadBaseURL: srv.URL,
	})
	if err == nil || !strings.Contains(err.Error(), "GITHUB_TOKEN") {
		t.Fatalf("expected missing GITHUB_TOKEN error, got: %v", err)
	}
	if strings.TrimSpace(runGit(t, gitRepo, "tag", "-l")) != "" {
		t.Fatal("failed missing-token run must not create git tag")
	}

	// Run 1: creates tag, pushes to bare remote, creates release, uploads assets.
	var logBuf bytes.Buffer
	outDir := filepath.Join(t.TempDir(), "rel1")
	targets, _ := ResolveTargets([]string{"logs", "dialtone-agent"})
	platforms, _ := ParsePlatforms("linux/amd64,darwin/arm64")

	rep1, err := RunTag(ctx, TagOptions{
		RepoRoot:      gitRepo,
		CLIDir:        cliDir,
		Version:       "v0.99.1",
		OutDir:        outDir,
		Targets:       targets,
		Platforms:     platforms,
		AgentSource:   AgentSourceOptions{LocalDir: agentDir},
		GitHubRepo:    "timcash/dialtone",
		Token:         secretToken,
		APIBaseURL:    srv.URL,
		UploadBaseURL: srv.URL,
		LogOut:        &logBuf,
	})
	if err != nil {
		t.Fatalf("RunTag live run 1: %v", err)
	}

	if !rep1.TagCreated || rep1.TagExisted || !rep1.TagPushed || !rep1.ReleaseCreated {
		t.Fatalf("unexpected run 1 status: %+v", rep1)
	}
	// 2 targets x 2 platforms = 4 binaries + 4 .sha256 + 1 checksums.txt = 9 assets.
	if len(rep1.Assets) != 9 {
		t.Fatalf("expected 9 uploaded assets, got %d", len(rep1.Assets))
	}
	for _, a := range rep1.Assets {
		if !a.Uploaded || !strings.HasSuffix(a.DownloadURL, "/"+a.Name) {
			t.Fatalf("unexpected uploaded asset record: %+v", a)
		}
		if len(uploadedData[a.Name]) == 0 {
			t.Fatalf("mock server received empty upload for %s", a.Name)
		}
	}

	// Verify git tag was pushed to bare remote.
	remoteTags := runGit(t, bareRemote, "tag", "-l")
	if !strings.Contains(remoteTags, "v0.99.1") {
		t.Fatalf("expected v0.99.1 pushed to remote, got: %q", remoteTags)
	}

	// Verify secret token NEVER leaked into logs or JSON report.
	repJSON, _ := json.Marshal(rep1)
	if strings.Contains(logBuf.String(), secretToken) || strings.Contains(string(repJSON), secretToken) {
		t.Fatal("GitHub token leaked into logs or TagReport")
	}

	// Run 2: existing tag and existing release should be reused, existing assets replaced cleanly.
	rep2, err := RunTag(ctx, TagOptions{
		RepoRoot:      gitRepo,
		CLIDir:        cliDir,
		Version:       "v0.99.1",
		OutDir:        filepath.Join(t.TempDir(), "rel2"),
		Targets:       targets,
		Platforms:     platforms,
		AgentSource:   AgentSourceOptions{LocalDir: agentDir},
		GitHubRepo:    "timcash/dialtone",
		Token:         secretToken,
		APIBaseURL:    srv.URL,
		UploadBaseURL: srv.URL,
	})
	if err != nil {
		t.Fatalf("RunTag live run 2: %v", err)
	}
	if rep2.TagCreated || !rep2.TagExisted || rep2.ReleaseCreated {
		t.Fatalf("expected run 2 to reuse tag and release, got: %+v", rep2)
	}
	if len(deletedIDs) != 9 {
		t.Fatalf("expected 9 existing assets replaced on run 2, deleted=%d", len(deletedIDs))
	}
}

func targetNames(ts []Target) []string {
	out := make([]string, 0, len(ts))
	for _, t := range ts {
		out = append(out, t.Name)
	}
	return out
}

func stubAgentMain(label string) string {
	return fmt.Sprintf(`package main

import "fmt"

func main() {
	fmt.Println(%q)
}
`, label)
}

func writeStubAgentModule(t *testing.T, label string) string {
	t.Helper()
	dir := t.TempDir()
	if err := os.WriteFile(filepath.Join(dir, "go.mod"), []byte("module github.com/timcash/dialtone-agent\n\ngo 1.22\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "main.go"), []byte(stubAgentMain(label)), 0o644); err != nil {
		t.Fatal(err)
	}
	return dir
}

func initTempGitRepo(t *testing.T, remoteURL string) string {
	t.Helper()
	dir := t.TempDir()
	runGit(t, dir, "init", "-q")
	runGit(t, dir, "config", "user.email", "test@example.com")
	runGit(t, dir, "config", "user.name", "Test User")
	if err := os.WriteFile(filepath.Join(dir, "README.md"), []byte("test\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGit(t, dir, "add", ".")
	runGit(t, dir, "commit", "-q", "-m", "initial")
	if remoteURL != "" {
		runGit(t, dir, "remote", "add", "origin", remoteURL)
	}
	return dir
}

func runGit(t *testing.T, dir string, args ...string) string {
	t.Helper()
	cmd := exec.Command("git", args...)
	cmd.Dir = dir
	out, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("git %s in %s failed: %v\n%s", strings.Join(args, " "), dir, err, string(out))
	}
	return string(out)
}

func findRepoPaths(t *testing.T) (repoRoot, cliDir string) {
	t.Helper()
	wd, err := os.Getwd()
	if err != nil {
		t.Fatal(err)
	}
	dir := wd
	for {
		if _, err := os.Stat(filepath.Join(dir, "dialtone.json")); err == nil {
			return dir, filepath.Join(dir, "cli")
		}
		parent := filepath.Dir(dir)
		if parent == dir {
			t.Fatalf("could not find dialtone.json above %s", wd)
		}
		dir = parent
	}
}

func verifyExecutableMagic(t *testing.T, goos string, data []byte, name string) {
	t.Helper()
	if len(data) < 4 {
		t.Fatalf("binary %s too small (%d bytes)", name, len(data))
	}
	switch goos {
	case "linux":
		if !bytes.Equal(data[:4], []byte{0x7f, 'E', 'L', 'F'}) {
			t.Fatalf("linux binary %s does not start with ELF magic: %x", name, data[:4])
		}
	case "darwin":
		// 64-bit Mach-O little-endian magic (0xcffaedfe).
		if !bytes.Equal(data[:4], []byte{0xcf, 0xfa, 0xed, 0xfe}) {
			t.Fatalf("darwin binary %s does not start with Mach-O 64-bit magic: %x", name, data[:4])
		}
	}
}
