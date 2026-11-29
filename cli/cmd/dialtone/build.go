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
	"time"

	"github.com/timcash/dialtone/cli/internal/config"
	rt "github.com/timcash/dialtone/cli/internal/runtime"
)

type buildArtifact struct {
	Name   string `json:"name"`
	Path   string `json:"path"`
	SHA256 string `json:"sha256"`
	Bytes  int64  `json:"bytes"`
}

type buildReport struct {
	Schema         string          `json:"schema"`
	Name           string          `json:"name"`
	RuntimeVersion string          `json:"runtime_version"`
	CLIVersion     string          `json:"cli_version"`
	Profile        string          `json:"profile"`
	OS             string          `json:"os"`
	Arch           string          `json:"arch"`
	BuiltAt        string          `json:"built_at"`
	Artifacts      []buildArtifact `json:"artifacts"`
}

func runBuild(cfg *config.Config, args []string, stdout, _ io.Writer) error {
	fs := flag.NewFlagSet("build", flag.ContinueOnError)
	fs.SetOutput(io.Discard)
	profile := fs.String("profile", "release", "cargo build profile: release, debug, or dist")
	asJSON := fs.Bool("json", false, "output JSON summary")
	if err := fs.Parse(args); err != nil {
		return err
	}

	cargoBin, err := rt.LookupTool("cargo")
	if err != nil {
		return err
	}

	var cargoArgs []string
	var targetSubdir string
	switch *profile {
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
		return fmt.Errorf("unsupported profile %q (expected release, debug, or dist)", *profile)
	}

	streamOut := stdout
	if *asJSON {
		streamOut = nil
	}
	if !*asJSON {
		_, _ = fmt.Fprintf(stdout, "==> Building Rust runtime (%s profile)\n", *profile)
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
		Profile:        *profile,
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

	if *asJSON {
		_, err = stdout.Write(manifestBytes)
		return err
	}

	for _, a := range artifacts {
		_, _ = fmt.Fprintf(stdout, "staged %s (%d bytes) sha256=%s\n", a.Path, a.Bytes, a.SHA256)
	}
	_, _ = fmt.Fprintf(stdout, "wrote %s and .sha256 files under %s/\n", filepath.ToSlash(filepath.Join(cfg.Manifest.DistDir, "build-manifest.json")), cfg.Manifest.DistDir)
	return nil
}
