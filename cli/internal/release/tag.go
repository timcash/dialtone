package release

import (
	"context"
	"errors"
	"fmt"
	"io"
	"path/filepath"
	"strings"

	rt "github.com/timcash/dialtone/cli/internal/runtime"
)

// TagOptions configures the `dialtone tag` release workflow.
type TagOptions struct {
	RepoRoot      string
	CLIDir        string
	Version       string
	OutDir        string
	Targets       []Target
	Platforms     []Platform
	AgentSource   AgentSourceOptions
	GitHubRepo    string
	Remote        string
	Draft         bool
	Prerelease    bool
	DryRun        bool
	SkipGitPush   bool
	Token         string
	APIBaseURL    string
	UploadBaseURL string
	LogOut        io.Writer
}

// TagAssetReport describes one release asset produced (and optionally uploaded) by RunTag.
type TagAssetReport struct {
	Name        string `json:"name"`
	Kind        string `json:"kind"`
	Target      string `json:"target,omitempty"`
	GOOS        string `json:"goos,omitempty"`
	GOARCH      string `json:"goarch,omitempty"`
	Path        string `json:"path"`
	SHA256      string `json:"sha256"`
	Bytes       int64  `json:"bytes"`
	Uploaded    bool   `json:"uploaded"`
	DownloadURL string `json:"download_url,omitempty"`
}

// TagReport is the structured result returned by RunTag.
type TagReport struct {
	Schema         string           `json:"schema"`
	Version        string           `json:"version"`
	DryRun         bool             `json:"dry_run"`
	Repo           string           `json:"repo"`
	TagCreated     bool             `json:"tag_created"`
	TagExisted     bool             `json:"tag_existed"`
	TagPushed      bool             `json:"tag_pushed"`
	ReleaseCreated bool             `json:"release_created"`
	ReleaseURL     string           `json:"release_url,omitempty"`
	OutDir         string           `json:"out_dir"`
	Targets        []string         `json:"targets"`
	Platforms      []string         `json:"platforms"`
	AgentSource    *AgentSourceInfo `json:"agent_source,omitempty"`
	Assets         []TagAssetReport `json:"assets"`
}

// RunTag executes the tag/cross-build/checksum/release-upload workflow.
// When opts.DryRun is true, all binaries and checksums are built and listed without
// creating or pushing a git tag and without making any GitHub API requests.
func RunTag(ctx context.Context, opts TagOptions) (*TagReport, error) {
	version, err := ValidateVersionTag(opts.Version)
	if err != nil {
		return nil, err
	}

	targets := opts.Targets
	if len(targets) == 0 {
		targets = AllTargets()
	}
	platforms := opts.Platforms
	if len(platforms) == 0 {
		platforms = make([]Platform, len(DefaultReleasePlatforms))
		copy(platforms, DefaultReleasePlatforms)
	}

	remote := strings.TrimSpace(opts.Remote)
	if remote == "" {
		remote = "origin"
	}

	var owner, repo string
	if strings.TrimSpace(opts.GitHubRepo) != "" {
		owner, repo, err = ParseGitHubRepo(opts.GitHubRepo)
		if err != nil {
			return nil, err
		}
	} else {
		owner, repo, err = DetectGitHubRepo(ctx, opts.RepoRoot, remote)
		if err != nil {
			if !opts.DryRun {
				return nil, fmt.Errorf("detect GitHub repo from git remote %q (or pass --github-repo owner/repo): %w", remote, err)
			}
			// In dry-run mode allow running even in a repo without a GitHub remote configured.
			owner, repo = "unknown", "unknown"
		}
	}

	if !opts.DryRun && strings.TrimSpace(opts.Token) == "" {
		return nil, errors.New("missing GitHub token: set GITHUB_TOKEN (or GH_TOKEN) in the environment, or use --dry-run")
	}

	outDir := strings.TrimSpace(opts.OutDir)
	if outDir == "" {
		outDir = filepath.Join(opts.RepoRoot, "dist", "release", version)
	}

	buildRes, err := BuildMatrix(ctx, BuildOptions{
		RepoRoot:           opts.RepoRoot,
		CLIDir:             opts.CLIDir,
		OutDir:             outDir,
		Targets:            targets,
		Platforms:          platforms,
		AgentSource:        opts.AgentSource,
		WriteChecksumsFile: true,
		LogOut:             opts.LogOut,
	})
	if err != nil {
		return nil, err
	}

	assets, err := collectReleaseAssets(buildRes)
	if err != nil {
		return nil, err
	}

	targetNames := make([]string, 0, len(targets))
	for _, t := range targets {
		targetNames = append(targetNames, t.Name)
	}
	platformNames := make([]string, 0, len(platforms))
	for _, p := range platforms {
		platformNames = append(platformNames, p.String())
	}

	report := &TagReport{
		Schema:      "dialtone.tag.v1",
		Version:     version,
		DryRun:      opts.DryRun,
		Repo:        owner + "/" + repo,
		OutDir:      buildRes.OutDir,
		Targets:     targetNames,
		Platforms:   platformNames,
		AgentSource: buildRes.AgentSource,
		Assets:      assets,
	}

	gitBin, gitErr := rt.LookupTool("git")
	if gitErr == nil {
		report.TagExisted = gitTagExists(ctx, gitBin, opts.RepoRoot, version)
	}

	if opts.DryRun {
		return report, nil
	}

	if gitErr != nil {
		return nil, fmt.Errorf("git is required to tag a release: %w", gitErr)
	}

	if !report.TagExisted {
		if opts.LogOut != nil {
			_, _ = fmt.Fprintf(opts.LogOut, "==> Creating git tag %s\n", version)
		}
		res, err := rt.RunCommand(ctx, opts.RepoRoot, nil, nil, gitBin, "tag", "-a", version, "-m", "Release "+version)
		if err != nil {
			return nil, fmt.Errorf("git tag %s failed: %w\n%s", version, err, res.Output)
		}
		report.TagCreated = true
	} else if opts.LogOut != nil {
		_, _ = fmt.Fprintf(opts.LogOut, "==> Using existing git tag %s\n", version)
	}

	if !opts.SkipGitPush {
		if opts.LogOut != nil {
			_, _ = fmt.Fprintf(opts.LogOut, "==> Pushing git tag %s to %s\n", version, remote)
		}
		res, err := rt.RunCommand(ctx, opts.RepoRoot, nil, nil, gitBin, "push", remote, "refs/tags/"+version)
		if err != nil {
			return nil, fmt.Errorf("git push %s %s failed: %w\n%s", remote, version, err, redactURLCredentials(res.Output))
		}
		report.TagPushed = true
	}

	gh := NewGitHubClient(opts.Token, opts.APIBaseURL, opts.UploadBaseURL)
	prerelease := opts.Prerelease || IsPrereleaseVersion(version)

	if opts.LogOut != nil {
		_, _ = fmt.Fprintf(opts.LogOut, "==> Ensuring GitHub release %s on %s/%s\n", version, owner, repo)
	}
	rel, created, err := gh.EnsureRelease(ctx, owner, repo, CreateReleaseRequest{
		TagName:    version,
		Name:       version,
		Body:       buildReleaseBody(version, targets, platforms, buildRes.AgentSource),
		Draft:      opts.Draft,
		Prerelease: prerelease,
	})
	if err != nil {
		return nil, err
	}
	report.ReleaseCreated = created
	report.ReleaseURL = rel.HTMLURL

	for i := range report.Assets {
		a := &report.Assets[i]
		if opts.LogOut != nil {
			_, _ = fmt.Fprintf(opts.LogOut, "==> Uploading %s (%d bytes)\n", a.Name, a.Bytes)
		}
		uploaded, err := gh.UploadReleaseAsset(ctx, owner, repo, rel, a.Path)
		if err != nil {
			return nil, err
		}
		a.Uploaded = true
		a.DownloadURL = uploaded.BrowserDownloadURL
	}

	return report, nil
}

func gitTagExists(ctx context.Context, gitBin, repoRoot, tag string) bool {
	_, err := rt.RunCommand(ctx, repoRoot, nil, nil, gitBin, "rev-parse", "-q", "--verify", "refs/tags/"+tag)
	return err == nil
}

func collectReleaseAssets(buildRes *BuildResult) ([]TagAssetReport, error) {
	assets := make([]TagAssetReport, 0, len(buildRes.Artifacts)*2+1)
	for _, a := range buildRes.Artifacts {
		assets = append(assets, TagAssetReport{
			Name:   a.Name,
			Kind:   "binary",
			Target: a.Target,
			GOOS:   a.GOOS,
			GOARCH: a.GOARCH,
			Path:   a.Path,
			SHA256: a.SHA256,
			Bytes:  a.Bytes,
		})
		shaDigest, shaBytes, err := rt.HashFile(a.SHA256Path)
		if err != nil {
			return nil, fmt.Errorf("hash checksum file %s: %w", a.SHA256Path, err)
		}
		assets = append(assets, TagAssetReport{
			Name:   filepath.Base(a.SHA256Path),
			Kind:   "sha256",
			Target: a.Target,
			GOOS:   a.GOOS,
			GOARCH: a.GOARCH,
			Path:   a.SHA256Path,
			SHA256: shaDigest,
			Bytes:  shaBytes,
		})
	}
	if buildRes.ChecksumsFile != "" {
		sumDigest, sumBytes, err := rt.HashFile(buildRes.ChecksumsFile)
		if err != nil {
			return nil, fmt.Errorf("hash %s: %w", buildRes.ChecksumsFile, err)
		}
		assets = append(assets, TagAssetReport{
			Name:   filepath.Base(buildRes.ChecksumsFile),
			Kind:   "checksums",
			Path:   buildRes.ChecksumsFile,
			SHA256: sumDigest,
			Bytes:  sumBytes,
		})
	}
	return assets, nil
}

func buildReleaseBody(version string, targets []Target, platforms []Platform, agent *AgentSourceInfo) string {
	var b strings.Builder
	_, _ = fmt.Fprintf(&b, "Release %s binaries and SHA-256 checksums.\n\n", version)
	b.WriteString("Targets:\n")
	for _, t := range targets {
		_, _ = fmt.Fprintf(&b, "- `%s` (`%s`)\n", t.Name, t.Binary)
	}
	b.WriteString("\nPlatforms:\n")
	for _, p := range platforms {
		_, _ = fmt.Fprintf(&b, "- `%s`\n", p.String())
	}
	if agent != nil {
		_, _ = fmt.Fprintf(&b, "\n`dialtone-agent` source: `%s`\n", agent.DisplayLabel())
	}
	return b.String()
}
