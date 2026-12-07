package main

import (
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"strings"

	"github.com/timcash/dialtone/cli/internal/config"
)

const usageText = `dialtone CLI (Go dev/release CLI for the dialtone repository)

Usage:
  dialtone [--repo <dir>] <command> [flags]

Commands:
  build      Build host binaries for dialtone, logs, dialtone-agent (or Rust runtime) into dist/
  tag        Tag a release, cross-build all targets + SHA-256 checksums, and upload to GitHub
  test       Run xtask/Rust suite, Python installer tests, and Go CLI tests; log to logs/
  dev        Start the local Rust dialtone node on a loopback port and stop cleanly
  doctor     Diagnose local or remote node health, stuck updates, or tool PATH (doctor path)
  repair     Repair a stuck node self-update (log holders, supervisor restart, app relaunch)
  version    Print CLI, runtime, and protocol versions from dialtone.json
  help       Show this help text
`

type exitCodeError struct {
	code int
	err  error
}

func (e *exitCodeError) Error() string {
	if e.err != nil {
		return e.err.Error()
	}
	return fmt.Sprintf("exit status %d", e.code)
}

// Execute runs the CLI and returns a process exit code.
func Execute(args []string, stdout, stderr io.Writer) int {
	repoFlag := ""
	for len(args) > 0 {
		switch {
		case args[0] == "--repo" && len(args) >= 2:
			repoFlag = args[1]
			args = args[2:]
		case strings.HasPrefix(args[0], "--repo="):
			repoFlag = strings.TrimPrefix(args[0], "--repo=")
			args = args[1:]
		default:
			goto dispatch
		}
	}

dispatch:
	if len(args) == 0 {
		_, _ = io.WriteString(stdout, usageText)
		return 0
	}

	cmd := args[0]
	rest := args[1:]

	switch cmd {
	case "help", "-h", "--help":
		_, _ = io.WriteString(stdout, usageText)
		return 0
	case "doctor":
		if len(rest) > 0 && rest[0] == "path" {
			if runErr := runDoctorPath(rest[1:], stdout, stderr); runErr != nil {
				var codeErr *exitCodeError
				if errors.As(runErr, &codeErr) {
					if codeErr.err != nil {
						_, _ = fmt.Fprintf(stderr, "error: %v\n", codeErr.err)
					}
					return codeErr.code
				}
				_, _ = fmt.Fprintf(stderr, "error: %v\n", runErr)
				return 1
			}
			return 0
		}
	}

	cfg, err := loadConfig(repoFlag)
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "error: %v\n", err)
		return 1
	}

	var runErr error
	switch cmd {
	case "build":
		runErr = runBuild(cfg, rest, stdout, stderr)
	case "tag":
		runErr = runTag(cfg, rest, stdout, stderr)
	case "test":
		runErr = runTest(cfg, rest, stdout, stderr)
	case "dev":
		runErr = runDev(cfg, rest, stdout, stderr)
	case "doctor":
		runErr = runDoctor(cfg, rest, stdout, stderr)
	case "repair":
		runErr = runRepair(cfg, rest, stdout, stderr)
	case "version", "--version", "-v":
		runErr = runVersion(cfg, rest, stdout)
	default:
		runErr = fmt.Errorf("unknown command %q (run 'dialtone help')", cmd)
	}

	if runErr != nil {
		var codeErr *exitCodeError
		if errors.As(runErr, &codeErr) {
			if codeErr.err != nil {
				_, _ = fmt.Fprintf(stderr, "error: %v\n", codeErr.err)
			}
			return codeErr.code
		}
		_, _ = fmt.Fprintf(stderr, "error: %v\n", runErr)
		return 1
	}
	return 0
}

func loadConfig(repoFlag string) (*config.Config, error) {
	if strings.TrimSpace(repoFlag) != "" {
		return config.LoadFromRoot(repoFlag)
	}
	return config.Load("")
}

func runVersion(cfg *config.Config, args []string, stdout io.Writer) error {
	fs := flag.NewFlagSet("version", flag.ContinueOnError)
	fs.SetOutput(io.Discard)
	asJSON := fs.Bool("json", false, "output JSON")
	if err := fs.Parse(args); err != nil {
		return err
	}
	if *asJSON {
		enc := json.NewEncoder(stdout)
		enc.SetIndent("", "  ")
		return enc.Encode(cfg.Manifest)
	}
	_, err := fmt.Fprintf(
		stdout,
		"%s cli=%s runtime=%s (%s) protocol=%d\n",
		cfg.Manifest.Name,
		cfg.Manifest.CLIVersion,
		cfg.Manifest.RuntimeVersion,
		cfg.Manifest.RuntimeLanguage,
		cfg.Manifest.ProtocolVersion,
	)
	return err
}
