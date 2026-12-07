package main

import (
	"context"
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"time"

	"github.com/timcash/dialtone/cli/internal/config"
	"github.com/timcash/dialtone/cli/internal/release"
	rt "github.com/timcash/dialtone/cli/internal/runtime"
)

const buildUsageText = `Usage:
  dialtone build [target...] [flags]
  dialtone build runtime [--profile release|debug|dist] [--json]

Compile host-platform (GOOS/GOARCH) binaries into dist/ with .sha256 checksums.

Targets:
  all              Build dialtone, logs, and dialtone-agent (default)
  dialtone         Go CLI binary (dist/dialtone-cli-<goos>-<goarch>[.exe])
  logs             Standalone logs plugin (dist/dialtone-logs-<goos>-<goarch>[.exe])
  dialtone-agent   Standalone agent plugin (dist/dialtone-agent-<goos>-<goarch>[.exe])
  runtime          Rust dialtone runtime via cargo (also selected by --profile)

Flags:
  --target <list>      Comma-separated target(s) to build (same as positional targets)
  --out <dir>          Output directory (default: dist/)
  --agent-dir <dir>    Local checkout path for dialtone-agent (env: DIALTONE_AGENT_DIR)
  --agent-repo <url>   Git URL for dialtone-agent (env: DIALTONE_AGENT_REPO)
  --agent-ref <ref>    Git commit/branch/tag for dialtone-agent (env: DIALTONE_AGENT_REF)
  --profile <name>     Cargo profile for the Rust runtime: release, debug, or dist
  --json               Output structured JSON summary
  -h, --help           Show this help text

Examples:
  dialtone build
  dialtone build dialtone
  dialtone build logs
  dialtone build dialtone-agent --agent-ref main
  dialtone build runtime --profile release
`

type buildArtifact struct {
	Target string `json:"target,omitempty"`
	Binary string `json:"binary,omitempty"`
	GOOS   string `json:"goos,omitempty"`
	GOARCH string `json:"goarch,omitempty"`
	Name   string `json:"name"`
	Path   string `json:"path"`
	SHA256 string `json:"sha256"`
	Bytes  int64  `json:"bytes"`
	Source string `json:"source,omitempty"`
}

type buildReport struct {
	Schema         string                   `json:"schema"`
	Name           string                   `json:"name"`
	RuntimeVersion string                   `json:"runtime_version"`
	CLIVersion     string                   `json:"cli_version"`
	Profile        string                   `json:"profile,omitempty"`
	Targets        []string                 `json:"targets,omitempty"`
	OS             string                   `json:"os"`
	Arch           string                   `json:"arch"`
	OutDir         string                   `json:"out_dir,omitempty"`
	AgentSource    *release.AgentSourceInfo `json:"agent_source,omitempty"`
	BuiltAt        string                   `json:"built_at"`
	Artifacts      []buildArtifact          `json:"artifacts"`
}

func runBuild(cfg *config.Config, args []string, stdout, _ io.Writer) error {
	if isHelpArg(args) {
		_, _ = io.WriteString(stdout, buildUsageText)
		return nil
	}

	fs := flag.NewFlagSet("build", flag.ContinueOnError)
	fs.SetOutput(io.Discard)
	targetFlag := fs.String("target", "", "comma-separated target(s): dialtone, logs, dialtone-agent, all, runtime")
	outDirFlag := fs.String("out", "", "output directory (default: dist/)")
	agentDirFlag := fs.String("agent-dir", "", "local checkout path for dialtone-agent")
	agentRepoFlag := fs.String("agent-repo", "", "git repository URL for dialtone-agent")
	agentRefFlag := fs.String("agent-ref", "", "pinned git ref (commit SHA, tag, or branch) for dialtone-agent")
	profile := fs.String("profile", "release", "cargo build profile for runtime target: release, debug, or dist")
	asJSON := fs.Bool("json", false, "output JSON summary")

	if err := parseFlexibleFlags(fs, args); err != nil {
		return err
	}

	profileExplicit := false
	fs.Visit(func(f *flag.Flag) {
		if f.Name == "profile" {
			profileExplicit = true
		}
	})

	var requested []string
	if strings.TrimSpace(*targetFlag) != "" {
		requested = append(requested, *targetFlag)
	}
	requested = append(requested, fs.Args()...)

	// Preserve backwards compatibility with `dialtone build --profile <profile>` and `dialtone build runtime`.
	if isRustRuntimeBuildRequest(requested, profileExplicit) {
		return runRustRuntimeBuild(cfg, *profile, *asJSON, stdout)
	}

	targets, err := release.ResolveTargets(requested)
	if err != nil {
		return err
	}

	outDir := strings.TrimSpace(*outDirFlag)
	if outDir == "" {
		outDir = cfg.DistDir()
	}

	agentOpts := resolveAgentSourceOpts(cfg, *agentDirFlag, *agentRepoFlag, *agentRefFlag)

	var logOut io.Writer
	if !*asJSON {
		logOut = stdout
	}

	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Minute)
	defer cancel()

	host := release.HostPlatform()
	res, err := release.BuildMatrix(ctx, release.BuildOptions{
		RepoRoot:           cfg.RepoRoot,
		CLIDir:             cfg.CLIDir(),
		OutDir:             outDir,
		Targets:            targets,
		Platforms:          []release.Platform{host},
		AgentSource:        agentOpts,
		WriteChecksumsFile: false,
		LogOut:             logOut,
	})
	if err != nil {
		return err
	}

	artifacts := make([]buildArtifact, 0, len(res.Artifacts))
	targetNames := make([]string, 0, len(targets))
	for _, t := range targets {
		targetNames = append(targetNames, t.Name)
	}
	for _, a := range res.Artifacts {
		displayPath := displayRelPath(cfg.RepoRoot, a.Path)
		artifacts = append(artifacts, buildArtifact{
			Target: a.Target,
			Binary: a.Binary,
			GOOS:   a.GOOS,
			GOARCH: a.GOARCH,
			Name:   a.Name,
			Path:   displayPath,
			SHA256: a.SHA256,
			Bytes:  a.Bytes,
			Source: a.Source,
		})
	}

	report := buildReport{
		Schema:         "dialtone.build.v2",
		Name:           cfg.Manifest.Name,
		RuntimeVersion: cfg.Manifest.RuntimeVersion,
		CLIVersion:     cfg.Manifest.CLIVersion,
		Targets:        targetNames,
		OS:             host.GOOS,
		Arch:           host.GOARCH,
		OutDir:         displayRelPath(cfg.RepoRoot, res.OutDir),
		AgentSource:    res.AgentSource,
		BuiltAt:        time.Now().UTC().Format(time.RFC3339),
		Artifacts:      artifacts,
	}

	manifestBytes, err := json.MarshalIndent(report, "", "  ")
	if err != nil {
		return err
	}
	manifestBytes = append(manifestBytes, '\n')
	manifestPath := filepath.Join(res.OutDir, "build-manifest.json")
	if err := os.WriteFile(manifestPath, manifestBytes, 0o644); err != nil {
		return fmt.Errorf("write build manifest: %w", err)
	}
	manifestHash, _, err := rt.HashFile(manifestPath)
	if err != nil {
		return err
	}
	if err := rt.WriteSHA256File(manifestPath, manifestHash); err != nil {
		return err
	}

	if *asJSON {
		_, err = stdout.Write(manifestBytes)
		return err
	}

	for _, a := range artifacts {
		_, _ = fmt.Fprintf(stdout, "built %-14s %s (%d bytes) sha256=%s\n", a.Target, a.Path, a.Bytes, a.SHA256)
	}
	_, _ = fmt.Fprintf(stdout, "wrote %s and .sha256 files under %s/\n", displayRelPath(cfg.RepoRoot, manifestPath), report.OutDir)
	return nil
}

func isRustRuntimeBuildRequest(requested []string, profileExplicit bool) bool {
	if len(requested) == 0 {
		return profileExplicit
	}
	if len(requested) == 1 && strings.EqualFold(strings.TrimSpace(requested[0]), "runtime") {
		return true
	}
	return false
}

func runRustRuntimeBuild(cfg *config.Config, profile string, asJSON bool, stdout io.Writer) error {
	cargoBin, err := rt.LookupTool("cargo")
	if err != nil {
		return err
	}

	var cargoArgs []string
	var targetSubdir string
	switch profile {
	case "release":
		cargoArgs = []string{"build", "--release", "-p", cfg.Manifest.RuntimeBinary}
		targetSubdir = "release"
	case "debug":
		cargoArgs = []string{"build", "-p", cfg.Manifest.RuntimeBinary}
		targetSubdir = "debug"
	case "dist":
		cargoArgs = []string{"build", "--profile", "dist", "-p", cfg.Manifest.RuntimeBinary}
		targetSubdir = "dist"
	default:
		return fmt.Errorf("unsupported profile %q (expected release, debug, or dist)", profile)
	}

	streamOut := stdout
	if asJSON {
		streamOut = nil
	}
	if !asJSON {
		_, _ = fmt.Fprintf(stdout, "==> Building Rust runtime (%s profile)\n", profile)
	}

	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Minute)
	defer cancel()

	res, err := rt.RunCommand(ctx, cfg.RuntimeDir(), nil, streamOut, cargoBin, cargoArgs...)
	if err != nil {
		return fmt.Errorf("cargo build failed (exit %d): %w\n%s", res.ExitCode, err, res.Output)
	}

	exeName := cfg.Manifest.RuntimeBinary + rt.ExeSuffix()
	builtBin := filepath.Join(cfg.RuntimeDir(), "target", targetSubdir, exeName)
	if _, err := os.Stat(builtBin); err != nil {
		return fmt.Errorf("expected built binary at %s: %w", builtBin, err)
	}

	distDir := cfg.DistDir()
	if err := os.MkdirAll(distDir, 0o755); err != nil {
		return fmt.Errorf("create dist dir: %w", err)
	}

	assetName := rt.PlatformAssetName(cfg.Manifest.RuntimeBinary)
	stageTargets := []string{assetName}
	if exeName != assetName {
		stageTargets = append(stageTargets, exeName)
	}

	var artifacts []buildArtifact
	for _, name := range stageTargets {
		dst := filepath.Join(distDir, name)
		digest, size, err := rt.CopyFileWithSHA256(builtBin, dst)
		if err != nil {
			return err
		}
		artifacts = append(artifacts, buildArtifact{
			Name:   name,
			Path:   filepath.ToSlash(filepath.Join(cfg.Manifest.DistDir, name)),
			SHA256: digest,
			Bytes:  size,
		})
	}

	report := buildReport{
		Schema:         "dialtone.build.v1",
		Name:           cfg.Manifest.Name,
		RuntimeVersion: cfg.Manifest.RuntimeVersion,
		CLIVersion:     cfg.Manifest.CLIVersion,
		Profile:        profile,
		OS:             runtime.GOOS,
		Arch:           runtime.GOARCH,
		BuiltAt:        time.Now().UTC().Format(time.RFC3339),
		Artifacts:      artifacts,
	}

	manifestBytes, err := json.MarshalIndent(report, "", "  ")
	if err != nil {
		return err
	}
	manifestBytes = append(manifestBytes, '\n')
	manifestPath := filepath.Join(distDir, "build-manifest.json")
	if err := os.WriteFile(manifestPath, manifestBytes, 0o644); err != nil {
		return fmt.Errorf("write build manifest: %w", err)
	}
	manifestHash, _, err := rt.HashFile(manifestPath)
	if err != nil {
		return err
	}
	if err := rt.WriteSHA256File(manifestPath, manifestHash); err != nil {
		return err
	}

	if asJSON {
		_, err = stdout.Write(manifestBytes)
		return err
	}

	for _, a := range artifacts {
		_, _ = fmt.Fprintf(stdout, "staged %s (%d bytes) sha256=%s\n", a.Path, a.Bytes, a.SHA256)
	}
	_, _ = fmt.Fprintf(stdout, "wrote %s and .sha256 files under %s/\n", filepath.ToSlash(filepath.Join(cfg.Manifest.DistDir, "build-manifest.json")), cfg.Manifest.DistDir)
	return nil
}

func resolveAgentSourceOpts(cfg *config.Config, dirFlag, repoFlag, refFlag string) release.AgentSourceOptions {
	localDir := strings.TrimSpace(dirFlag)
	if localDir == "" {
		localDir = strings.TrimSpace(os.Getenv("DIALTONE_AGENT_DIR"))
	}
	repoURL := strings.TrimSpace(repoFlag)
	if repoURL == "" {
		repoURL = strings.TrimSpace(os.Getenv("DIALTONE_AGENT_REPO"))
	}
	if repoURL == "" {
		repoURL = release.DefaultAgentRepo
	}
	ref := strings.TrimSpace(refFlag)
	if ref == "" {
		ref = strings.TrimSpace(os.Getenv("DIALTONE_AGENT_REF"))
	}
	if ref == "" {
		ref = release.DefaultAgentRef
	}
	return release.AgentSourceOptions{
		LocalDir: localDir,
		RepoURL:  repoURL,
		Ref:      ref,
		CacheDir: filepath.Join(cfg.DistDir(), ".cache", "dialtone-agent"),
	}
}

func displayRelPath(base, target string) string {
	if rel, err := filepath.Rel(base, target); err == nil && !strings.HasPrefix(rel, "..") {
		return filepath.ToSlash(rel)
	}
	return filepath.ToSlash(target)
}
