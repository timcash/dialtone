package release

import (
	"context"
	"fmt"
	"io"
	"net/url"
	"os"
	"path/filepath"
	"regexp"
	"strings"

	rt "github.com/timcash/dialtone/cli/internal/runtime"
)

// AgentSourceOptions controls how the standalone dialtone-agent Go source is located or fetched.
type AgentSourceOptions struct {
	// LocalDir points to an existing local checkout of timcash/dialtone-agent.
	// When set, git fetching is skipped.
	LocalDir string
	// RepoURL is the git remote used when LocalDir is empty (default: DefaultAgentRepo).
	RepoURL string
	// Ref is the git commit SHA, tag, or branch to check out (default: DefaultAgentRef).
	Ref string
	// CacheDir is where the git checkout is cached when fetching from RepoURL.
	CacheDir string
}

// AgentSourceInfo records how the dialtone-agent source was resolved for a build.
type AgentSourceInfo struct {
	Mode    string `json:"mode"`
	Dir     string `json:"dir"`
	RepoURL string `json:"repo_url,omitempty"`
	Ref     string `json:"ref,omitempty"`
	Commit  string `json:"commit,omitempty"`
}

// DisplayLabel returns a short, human-readable provenance label for logs and manifests.
func (a AgentSourceInfo) DisplayLabel() string {
	if a.Mode == "local" {
		if a.Commit != "" && len(a.Commit) >= 12 {
			return fmt.Sprintf("local:%s@%s", a.Dir, a.Commit[:12])
		}
		return "local:" + a.Dir
	}
	ref := a.Commit
	if len(ref) > 12 {
		ref = ref[:12]
	}
	if ref == "" {
		ref = a.Ref
	}
	return fmt.Sprintf("%s@%s", sanitizeURL(a.RepoURL), ref)
}

var fullHexSHARE = regexp.MustCompile(`^[0-9a-fA-F]{40}$`)

// ResolveAgentSource locates a local dialtone-agent checkout or fetches it from git at the configured ref.
func ResolveAgentSource(ctx context.Context, opts AgentSourceOptions, logW io.Writer) (AgentSourceInfo, error) {
	if dir := strings.TrimSpace(opts.LocalDir); dir != "" {
		absDir, err := filepath.Abs(dir)
		if err != nil {
			return AgentSourceInfo{}, fmt.Errorf("resolve agent dir %q: %w", dir, err)
		}
		if err := verifyGoModuleDir(absDir); err != nil {
			return AgentSourceInfo{}, fmt.Errorf("invalid dialtone-agent local dir %s: %w", absDir, err)
		}
		info := AgentSourceInfo{
			Mode: "local",
			Dir:  absDir,
		}
		if gitBin, err := rt.LookupTool("git"); err == nil {
			if commit, err := gitHeadCommit(ctx, gitBin, absDir); err == nil {
				info.Commit = commit
			}
		}
		return info, nil
	}

	repoURL := strings.TrimSpace(opts.RepoURL)
	if repoURL == "" {
		repoURL = DefaultAgentRepo
	}
	ref := strings.TrimSpace(opts.Ref)
	if ref == "" {
		ref = DefaultAgentRef
	}
	cacheDir := strings.TrimSpace(opts.CacheDir)
	if cacheDir == "" {
		return AgentSourceInfo{}, fmt.Errorf("agent cache directory is required when fetching %s", sanitizeURL(repoURL))
	}
	absCache, err := filepath.Abs(cacheDir)
	if err != nil {
		return AgentSourceInfo{}, fmt.Errorf("resolve agent cache dir: %w", err)
	}

	gitBin, err := rt.LookupTool("git")
	if err != nil {
		return AgentSourceInfo{}, fmt.Errorf("git is required to fetch dialtone-agent: %w", err)
	}

	safeRepo := sanitizeURL(repoURL)
	if canReuseCachedCommit(ctx, gitBin, absCache, repoURL, ref) {
		if err := verifyGoModuleDir(absCache); err == nil {
			if logW != nil {
				_, _ = fmt.Fprintf(logW, "==> Using cached dialtone-agent source (%s @ %s)\n", safeRepo, shortRef(ref))
			}
			return AgentSourceInfo{
				Mode:    "git",
				Dir:     absCache,
				RepoURL: safeRepo,
				Ref:     ref,
				Commit:  strings.ToLower(ref),
			}, nil
		}
	}

	if logW != nil {
		_, _ = fmt.Fprintf(logW, "==> Fetching dialtone-agent from %s at ref %s\n", safeRepo, shortRef(ref))
	}

	if err := os.MkdirAll(absCache, 0o755); err != nil {
		return AgentSourceInfo{}, fmt.Errorf("create agent cache dir %s: %w", absCache, err)
	}

	gitDir := filepath.Join(absCache, ".git")
	if _, err := os.Stat(gitDir); os.IsNotExist(err) {
		if res, err := rt.RunCommand(ctx, absCache, nil, nil, gitBin, "init", "-q"); err != nil {
			return AgentSourceInfo{}, fmt.Errorf("git init in %s failed: %w\n%s", absCache, err, res.Output)
		}
	}

	// Ensure origin points to the requested repo URL.
	if _, err := rt.RunCommand(ctx, absCache, nil, nil, gitBin, "remote", "set-url", "origin", repoURL); err != nil {
		if res, addErr := rt.RunCommand(ctx, absCache, nil, nil, gitBin, "remote", "add", "origin", repoURL); addErr != nil {
			return AgentSourceInfo{}, fmt.Errorf("configure git remote origin for %s: %w\n%s", safeRepo, addErr, redactURLCredentials(res.Output))
		}
	}

	fetchedToFetchHead := false
	if _, err := rt.RunCommand(ctx, absCache, nil, nil, gitBin, "fetch", "--depth", "1", "origin", ref); err == nil {
		fetchedToFetchHead = true
	} else {
		// Fallback for remotes that do not advertise shallow fetch of arbitrary SHAs.
		res, fallbackErr := rt.RunCommand(ctx, absCache, nil, nil, gitBin, "fetch", "origin")
		if fallbackErr != nil {
			return AgentSourceInfo{}, fmt.Errorf("git fetch %s (%s) failed: %w\n%s", safeRepo, shortRef(ref), fallbackErr, redactURLCredentials(res.Output))
		}
	}

	checkoutTarget := ref
	if fetchedToFetchHead {
		checkoutTarget = "FETCH_HEAD"
	}
	if res, err := rt.RunCommand(ctx, absCache, nil, nil, gitBin, "checkout", "-q", "--force", checkoutTarget); err != nil {
		return AgentSourceInfo{}, fmt.Errorf("git checkout %s for %s failed: %w\n%s", shortRef(ref), safeRepo, err, res.Output)
	}
	_, _ = rt.RunCommand(ctx, absCache, nil, nil, gitBin, "clean", "-fdx")

	if err := verifyGoModuleDir(absCache); err != nil {
		return AgentSourceInfo{}, fmt.Errorf("fetched dialtone-agent source is missing go.mod: %w", err)
	}

	commit, _ := gitHeadCommit(ctx, gitBin, absCache)
	return AgentSourceInfo{
		Mode:    "git",
		Dir:     absCache,
		RepoURL: safeRepo,
		Ref:     ref,
		Commit:  commit,
	}, nil
}

func canReuseCachedCommit(ctx context.Context, gitBin, cacheDir, repoURL, ref string) bool {
	if !fullHexSHARE.MatchString(ref) {
		return false
	}
	if _, err := os.Stat(filepath.Join(cacheDir, ".git")); err != nil {
		return false
	}
	res, err := rt.RunCommand(ctx, cacheDir, nil, nil, gitBin, "remote", "get-url", "origin")
	if err != nil || sanitizeURL(strings.TrimSpace(res.Output)) != sanitizeURL(repoURL) {
		return false
	}
	head, err := gitHeadCommit(ctx, gitBin, cacheDir)
	if err != nil || !strings.EqualFold(head, ref) {
		return false
	}
	statusRes, err := rt.RunCommand(ctx, cacheDir, nil, nil, gitBin, "status", "--porcelain")
	if err != nil || strings.TrimSpace(statusRes.Output) != "" {
		return false
	}
	return true
}

func gitHeadCommit(ctx context.Context, gitBin, dir string) (string, error) {
	res, err := rt.RunCommand(ctx, dir, nil, nil, gitBin, "rev-parse", "HEAD")
	if err != nil {
		return "", err
	}
	return strings.TrimSpace(res.Output), nil
}

func verifyGoModuleDir(dir string) error {
	info, err := os.Stat(dir)
	if err != nil {
		return err
	}
	if !info.IsDir() {
		return fmt.Errorf("%s is not a directory", dir)
	}
	modPath := filepath.Join(dir, "go.mod")
	modInfo, err := os.Stat(modPath)
	if err != nil {
		return fmt.Errorf("go.mod not found in %s: %w", dir, err)
	}
	if modInfo.IsDir() {
		return fmt.Errorf("%s is a directory", modPath)
	}
	return nil
}

func shortRef(ref string) string {
	if fullHexSHARE.MatchString(ref) {
		return ref[:12]
	}
	return ref
}

var urlCredsRE = regexp.MustCompile(`(https?://)([^/@\s:]+:[^/@\s]+@)`)

// redactURLCredentials scrubs user:password@ segments from any HTTP(S) URLs in text.
func redactURLCredentials(s string) string {
	return urlCredsRE.ReplaceAllString(s, "${1}[REDACTED]@")
}

// sanitizeURL strips any embedded credentials from a URL before printing or recording it.
func sanitizeURL(raw string) string {
	u, err := url.Parse(raw)
	if err != nil {
		return raw
	}
	if u.User != nil {
		u.User = nil
	}
	return u.String()
}
