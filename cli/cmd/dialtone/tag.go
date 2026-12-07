package main

import (
	"context"
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"path/filepath"
	"strings"
	"time"

	"github.com/timcash/dialtone/cli/internal/config"
	"github.com/timcash/dialtone/cli/internal/release"
)

const tagUsageText = `Usage:
  dialtone tag <version> [flags]

Create (or reuse) a git tag, cross-build dialtone, logs, and dialtone-agent for
linux/amd64, linux/arm64, darwin/arm64, and darwin/amd64, generate SHA-256
checksums, and upload all assets to the GitHub Release for that tag.

Authentication:
  Reads GITHUB_TOKEN (or GH_TOKEN) from the environment when uploading.
  Tokens are never printed. Use --dry-run to build and list assets locally
  without tagging, pushing, or calling the GitHub API.

Flags:
  --dry-run                Cross-build and list assets without tagging or uploading
  --targets <list>         Comma-separated targets (default: dialtone,logs,dialtone-agent)
  --platforms <list>       Comma-separated goos/goarch list
                           (default: linux/amd64,linux/arm64,darwin/arm64,darwin/amd64)
  --out <dir>              Output directory (default: dist/release/<version>)
  --github-repo <o/r>      GitHub owner/repo (default: detected from git remote origin)
  --remote <name>          Git remote to push tag to (default: origin)
  --agent-dir <dir>        Local checkout path for dialtone-agent (env: DIALTONE_AGENT_DIR)
  --agent-repo <url>       Git URL for dialtone-agent (env: DIALTONE_AGENT_REPO)
  --agent-ref <ref>        Git commit/branch/tag for dialtone-agent (env: DIALTONE_AGENT_REF)
  --draft                  Create the GitHub release as a draft
  --prerelease             Mark the GitHub release as a prerelease
  --no-push                Do not push the git tag to the remote
  --json                   Output structured JSON report
  -h, --help               Show this help text

Examples:
  dialtone tag vX.Y.Z --dry-run
  GITHUB_TOKEN=... dialtone tag vX.Y.Z
  dialtone tag vX.Y.Z --targets dialtone,logs --platforms linux/amd64,darwin/arm64 --dry-run
`

func runTag(cfg *config.Config, args []string, stdout, _ io.Writer) error {
	if len(args) == 0 || isHelpArg(args) {
		_, _ = io.WriteString(stdout, tagUsageText)
		if len(args) == 0 {
			return fmt.Errorf("tag requires a version argument (e.g. dialtone tag vX.Y.Z --dry-run)")
		}
		return nil
	}

	fs := flag.NewFlagSet("tag", flag.ContinueOnError)
	fs.SetOutput(io.Discard)
	dryRun := fs.Bool("dry-run", false, "build and list assets without tagging or uploading")
	targetsFlag := fs.String("targets", "", "comma-separated targets (default: dialtone,logs,dialtone-agent)")
	platformsFlag := fs.String("platforms", "", "comma-separated goos/goarch list")
	outDirFlag := fs.String("out", "", "output directory (default: dist/release/<version>)")
	githubRepoFlag := fs.String("github-repo", "", "GitHub owner/repo (default: detected from git remote)")
	remoteFlag := fs.String("remote", "origin", "git remote to push the tag to")
	agentDirFlag := fs.String("agent-dir", "", "local checkout path for dialtone-agent")
	agentRepoFlag := fs.String("agent-repo", "", "git repository URL for dialtone-agent")
	agentRefFlag := fs.String("agent-ref", "", "pinned git ref (commit SHA, tag, or branch) for dialtone-agent")
	draftFlag := fs.Bool("draft", false, "create GitHub release as draft")
	prereleaseFlag := fs.Bool("prerelease", false, "mark GitHub release as prerelease")
	noPushFlag := fs.Bool("no-push", false, "skip pushing the git tag to the remote")
	asJSON := fs.Bool("json", false, "output structured JSON report")

	if err := parseFlexibleFlags(fs, args); err != nil {
		return err
	}

	if fs.NArg() < 1 {
		return fmt.Errorf("tag requires a version argument (e.g. dialtone tag vX.Y.Z --dry-run)")
	}
	if fs.NArg() > 1 {
		return fmt.Errorf("unexpected extra arguments: %s", strings.Join(fs.Args()[1:], " "))
	}

	versionArg := fs.Arg(0)
	var targetInput []string
	if strings.TrimSpace(*targetsFlag) != "" {
		targetInput = []string{*targetsFlag}
	}
	targets, err := release.ResolveTargets(targetInput)
	if err != nil {
		return err
	}

	platforms, err := release.ParsePlatforms(*platformsFlag)
	if err != nil {
		return err
	}

	token := ""
	if !*dryRun {
		token, _ = release.LookupGitHubToken()
	}

	outDir := strings.TrimSpace(*outDirFlag)
	if outDir == "" {
		if norm, normErr := release.ValidateVersionTag(versionArg); normErr == nil {
			outDir = filepath.Join(cfg.DistDir(), "release", norm)
		}
	}

	var logOut io.Writer
	if !*asJSON {
		logOut = stdout
	}

	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Minute)
	defer cancel()

	report, err := release.RunTag(ctx, release.TagOptions{
		RepoRoot:    cfg.RepoRoot,
		CLIDir:      cfg.CLIDir(),
		Version:     versionArg,
		OutDir:      outDir,
		Targets:     targets,
		Platforms:   platforms,
		AgentSource: resolveAgentSourceOpts(cfg, *agentDirFlag, *agentRepoFlag, *agentRefFlag),
		GitHubRepo:  strings.TrimSpace(*githubRepoFlag),
		Remote:      strings.TrimSpace(*remoteFlag),
		Draft:       *draftFlag,
		Prerelease:  *prereleaseFlag,
		DryRun:      *dryRun,
		SkipGitPush: *noPushFlag,
		Token:       token,
		LogOut:      logOut,
	})
	if err != nil {
		return err
	}

	// Normalize paths relative to repo root when inside the workspace.
	report.OutDir = displayRelPath(cfg.RepoRoot, report.OutDir)
	for i := range report.Assets {
		report.Assets[i].Path = displayRelPath(cfg.RepoRoot, report.Assets[i].Path)
	}

	if *asJSON {
		enc := json.NewEncoder(stdout)
		enc.SetIndent("", "  ")
		return enc.Encode(report)
	}

	mode := "RELEASE"
	if report.DryRun {
		mode = "DRY-RUN"
	}
	_, _ = fmt.Fprintf(stdout, "\nTag Summary (%s)\n", mode)
	_, _ = fmt.Fprintf(stdout, "  version:   %s\n", report.Version)
	_, _ = fmt.Fprintf(stdout, "  repo:      %s\n", report.Repo)
	_, _ = fmt.Fprintf(stdout, "  out_dir:   %s\n", report.OutDir)
	_, _ = fmt.Fprintf(stdout, "  targets:   %s\n", strings.Join(report.Targets, ", "))
	_, _ = fmt.Fprintf(stdout, "  platforms: %s\n", strings.Join(report.Platforms, ", "))
	if report.AgentSource != nil {
		_, _ = fmt.Fprintf(stdout, "  agent_src: %s\n", report.AgentSource.DisplayLabel())
	}
	if report.DryRun {
		_, _ = fmt.Fprintf(stdout, "  git_tag:   dry-run (exists=%v, no tag created or pushed)\n", report.TagExisted)
		_, _ = fmt.Fprintf(stdout, "  upload:    dry-run (no GitHub API calls made)\n")
	} else {
		_, _ = fmt.Fprintf(stdout, "  git_tag:   created=%v existed=%v pushed=%v\n", report.TagCreated, report.TagExisted, report.TagPushed)
		if report.ReleaseURL != "" {
			_, _ = fmt.Fprintf(stdout, "  release:   %s (created=%v)\n", report.ReleaseURL, report.ReleaseCreated)
		}
	}
	_, _ = fmt.Fprintf(stdout, "  assets (%d):\n", len(report.Assets))
	for _, a := range report.Assets {
		status := ""
		if a.Uploaded && a.DownloadURL != "" {
			status = " -> " + a.DownloadURL
		}
		_, _ = fmt.Fprintf(stdout, "    - %-36s %-9s %9d bytes  sha256=%s%s\n", a.Name, a.Kind, a.Bytes, a.SHA256[:12], status)
	}
	return nil
}
