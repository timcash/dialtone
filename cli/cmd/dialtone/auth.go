package main

import (
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strings"

	"github.com/timcash/dialtone/cli/internal/config"
	rt "github.com/timcash/dialtone/cli/internal/runtime"
)

type authReport struct {
	Schema          string        `json:"schema"`
	Ready           bool          `json:"ready"`
	RepoRoot        string        `json:"repo_root"`
	ManifestValid   bool          `json:"manifest_valid"`
	ProtocolVersion int           `json:"protocol_version"`
	UsesGH          bool          `json:"uses_gh"`
	UsesUV          bool          `json:"uses_uv"`
	Directories     []string      `json:"directories"`
	Toolchains      []rt.ToolInfo `json:"toolchains"`
	Warnings        []string      `json:"warnings,omitempty"`
}

func runAuth(cfg *config.Config, args []string, stdout, _ io.Writer) error {
	fs := flag.NewFlagSet("auth", flag.ContinueOnError)
	fs.SetOutput(io.Discard)
	asJSON := fs.Bool("json", false, "output JSON readiness report")
	strict := fs.Bool("strict", false, "fail if optional toolchains such as python3 are missing")
	if err := fs.Parse(args); err != nil {
		return err
	}

	dirs := []string{cfg.DistDir(), cfg.LogsDir()}
	for _, dir := range dirs {
		if err := os.MkdirAll(dir, 0o755); err != nil {
			return fmt.Errorf("prepare workspace directory %s: %w", dir, err)
		}
	}

	tools := []rt.ToolInfo{
		rt.ProbeTool("go", []string{"go"}, []string{"version"}),
		rt.ProbeTool("cargo", []string{"cargo"}, []string{"--version"}),
		rt.ProbeTool("rustc", []string{"rustc"}, []string{"--version"}),
		rt.ProbeTool("git", []string{"git"}, []string{"--version"}),
		rt.ProbePython(),
	}

	required := map[string]bool{
		"go":    true,
		"cargo": true,
		"rustc": true,
		"git":   true,
	}

	ready := true
	var warnings []string
	var missingRequired []string

	for _, t := range tools {
		if !t.Found {
			if required[t.Name] || *strict {
				ready = false
				missingRequired = append(missingRequired, t.Name)
			} else {
				warnings = append(warnings, fmt.Sprintf("%s not found (needed for Python installer tests)", t.Name))
			}
		}
	}

	if giBytes, err := os.ReadFile(filepath.Join(cfg.RepoRoot, ".gitignore")); err == nil {
		gi := string(giBytes)
		if !strings.Contains(gi, "dist/") {
			warnings = append(warnings, ".gitignore does not ignore dist/")
		}
		if !strings.Contains(gi, "logs/") {
			warnings = append(warnings, ".gitignore does not ignore logs/")
		}
	}

	report := authReport{
		Schema:          "dialtone.auth.v1",
		Ready:           ready,
		RepoRoot:        cfg.RepoRoot,
		ManifestValid:   true,
		ProtocolVersion: cfg.Manifest.ProtocolVersion,
		UsesGH:          false,
		UsesUV:          false,
		Directories:     []string{cfg.Manifest.DistDir, cfg.Manifest.LogsDir},
		Toolchains:      tools,
		Warnings:        warnings,
	}

	if *asJSON {
		enc := json.NewEncoder(stdout)
		enc.SetIndent("", "  ")
		_ = enc.Encode(report)
	} else {
		_, _ = fmt.Fprintf(stdout, "Environment Check (no gh, no uv)\n")
		_, _ = fmt.Fprintf(stdout, "  manifest: %s (protocol_version=%d)\n", config.ManifestFileName, cfg.Manifest.ProtocolVersion)
		_, _ = fmt.Fprintf(stdout, "  dirs:     %s/, %s/ ready\n", cfg.Manifest.DistDir, cfg.Manifest.LogsDir)
		for _, t := range tools {
			if t.Found {
				_, _ = fmt.Fprintf(stdout, "  [OK]   %-8s %s (%s)\n", t.Name, t.Version, t.Path)
			} else {
				label := "WARN"
				if required[t.Name] || *strict {
					label = "FAIL"
				}
				_, _ = fmt.Fprintf(stdout, "  [%s] %-8s %s\n", label, t.Name, t.Error)
			}
		}
		for _, w := range warnings {
			_, _ = fmt.Fprintf(stdout, "  warning: %s\n", w)
		}
	}

	if !ready {
		return fmt.Errorf("missing required toolchains: %s", strings.Join(missingRequired, ", "))
	}
	return nil
}
