package main

import (
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strings"

	"github.com/timcash/dialtone/cli/internal/config"
	rt "github.com/timcash/dialtone/cli/internal/runtime"
)

type deployArtifactCheck struct {
	Name          string `json:"name"`
	Present       bool   `json:"present"`
	ChecksumFile  string `json:"checksum_file"`
	ChecksumValid bool   `json:"checksum_valid"`
	SHA256        string `json:"sha256,omitempty"`
}

type deployPlan struct {
	Schema         string                `json:"schema"`
	DryRun         bool                  `json:"dry_run"`
	RemoteChanges  bool                  `json:"remote_changes"`
	Repo           string                `json:"repo"`
	RuntimeVersion string                `json:"runtime_version"`
	CLIVersion     string                `json:"cli_version"`
	DistDir        string                `json:"dist_dir"`
	Artifacts      []deployArtifactCheck `json:"artifacts"`
	Steps          []string              `json:"steps"`
	Note           string                `json:"note"`
}

func runDeploy(cfg *config.Config, args []string, stdout, _ io.Writer) error {
	fs := flag.NewFlagSet("deploy", flag.ContinueOnError)
	fs.SetOutput(io.Discard)
	asJSON := fs.Bool("json", false, "output dry-run plan as JSON")
	dryRun := fs.Bool("dry-run", true, "dry-run only (always true)")
	if err := fs.Parse(args); err != nil {
		return err
	}
	if !*dryRun {
		return errors.New("deploy is dry-run only; live remote deploys are disabled")
	}

	distDir := cfg.DistDir()
	asset := rt.PlatformAssetName(cfg.Manifest.RuntimeBinary)
	checks := []deployArtifactCheck{checkDistArtifact(distDir, asset)}
	if entries, err := os.ReadDir(distDir); err == nil {
		for _, e := range entries {
			if e.IsDir() {
				continue
			}
			name := e.Name()
			if name == asset || strings.HasSuffix(name, ".sha256") || name == "build-manifest.json" {
				continue
			}
			if _, err := os.Stat(filepath.Join(distDir, name+".sha256")); err != nil {
				continue
			}
			checks = append(checks, checkDistArtifact(distDir, name))
		}
	}

	plan := deployPlan{
		Schema:         "dialtone.deploy.plan.v1",
		DryRun:         true,
		RemoteChanges:  false,
		Repo:           cfg.Manifest.Name,
		RuntimeVersion: cfg.Manifest.RuntimeVersion,
		CLIVersion:     cfg.Manifest.CLIVersion,
		DistDir:        cfg.Manifest.DistDir,
		Artifacts:      checks,
		Steps: []string{
			"1. Verify dist/ binaries and matching .sha256 checksum files",
			"2. Package /code source bundle with dialtone code",
			"3. Stage signed release manifest (offline verification only)",
			"4. Dry-run stop: no remote hosts, releases, or hosted routes modified",
		},
		Note: "DRY-RUN ONLY: no remote changes, no deploys, no hosted modifications were performed.",
	}

	if *asJSON {
		enc := json.NewEncoder(stdout)
		enc.SetIndent("", "  ")
		return enc.Encode(plan)
	}

	_, _ = fmt.Fprintf(stdout, "Deploy Plan (DRY-RUN ONLY)\n")
	_, _ = fmt.Fprintf(stdout, "  repo:            %s\n", plan.Repo)
	_, _ = fmt.Fprintf(stdout, "  runtime_version: %s\n", plan.RuntimeVersion)
	_, _ = fmt.Fprintf(stdout, "  cli_version:     %s\n", plan.CLIVersion)
	_, _ = fmt.Fprintf(stdout, "  dist_dir:        %s\n", plan.DistDir)
	_, _ = fmt.Fprintf(stdout, "  artifacts:\n")
	for _, a := range plan.Artifacts {
		state := "missing (run 'dialtone build' first)"
		if a.Present {
			if a.ChecksumValid {
				state = fmt.Sprintf("present, sha256 verified (%s)", a.SHA256[:12])
			} else {
				state = "present, checksum missing or mismatched"
			}
		}
		_, _ = fmt.Fprintf(stdout, "    - %s: %s\n", a.Name, state)
	}
	_, _ = fmt.Fprintf(stdout, "  steps:\n")
	for _, s := range plan.Steps {
		_, _ = fmt.Fprintf(stdout, "    %s\n", s)
	}
	_, _ = fmt.Fprintf(stdout, "%s\n", plan.Note)
	return nil
}

func checkDistArtifact(distDir, name string) deployArtifactCheck {
	target := filepath.Join(distDir, name)
	shaFile := target + ".sha256"
	check := deployArtifactCheck{
		Name:         name,
		ChecksumFile: name + ".sha256",
	}
	digest, _, err := rt.HashFile(target)
	if err != nil {
		return check
	}
	check.Present = true
	check.SHA256 = digest
	raw, err := os.ReadFile(shaFile)
	if err != nil {
		return check
	}
	fields := strings.Fields(string(raw))
	if len(fields) >= 1 && strings.EqualFold(fields[0], digest) {
		check.ChecksumValid = true
	}
	return check
}
