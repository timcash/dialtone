package main

import (
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"strings"
	"time"

	"github.com/timcash/dialtone/cli/internal/config"
	rt "github.com/timcash/dialtone/cli/internal/runtime"
)

const usageText = `dialtone CLI (Go wrapper for the Rust dialtone runtime)

Usage:
  dialtone [--repo <dir>] <command> [flags]

Commands:
  build      Build host binaries for dialtone, logs, dialtone-agent (or Rust runtime) into dist/
  tag        Tag a release, cross-build all targets + SHA-256 checksums, and upload to GitHub
  test       Run xtask/Rust suite, Python installer tests, and Go CLI tests; log to logs/
  dev        Start the local Rust dialtone node on a loopback port and stop cleanly
  serve      Alias for dev
  deploy     Dry-run only deployment plan (makes no remote or hosted changes)
  auth       Check toolchains and ready a fresh local environment (no gh or uv)
  code       Package or serve the repository source tree for /code
  git        Read-only repository git status, branch, and recent commits
  api        Query a local loopback dialtone node HTTP API
  doctor     Diagnose local or remote node health, stuck updates, or tool PATH (doctor path)
  repair     Repair a stuck node self-update (log holders, supervisor restart, app relaunch)
  logs       Read redacted recent logs of desktop apps and CLI agents locally or via --node
  runtime    Invoke the built Rust dialtone binary directly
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
	case "logs":
		if runErr := runLogs(rest, stdout, stderr); runErr != nil {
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
	case "dev", "serve":
		runErr = runDev(cfg, rest, stdout, stderr)
	case "deploy":
		runErr = runDeploy(cfg, rest, stdout, stderr)
	case "auth":
		runErr = runAuth(cfg, rest, stdout, stderr)
	case "code":
		runErr = runCode(cfg, rest, stdout, stderr)
	case "git":
		runErr = runGit(cfg, rest, stdout, stderr)
	case "api":
		runErr = runAPI(cfg, rest, stdout, stderr)
	case "doctor":
		runErr = runDoctor(cfg, rest, stdout, stderr)
	case "repair":
		runErr = runRepair(cfg, rest, stdout, stderr)
	case "runtime":
		runErr = runRuntimePassthrough(cfg, rest, stdout, stderr)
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

func runGit(cfg *config.Config, args []string, stdout, stderr io.Writer) error {
	gitBin, err := rt.LookupTool("git")
	if err != nil {
		return err
	}
	sub := "status"
	if len(args) > 0 {
		sub = args[0]
	}
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()

	var gitArgs []string
	switch sub {
	case "status":
		gitArgs = []string{"status", "--short", "--branch"}
	case "branch":
		gitArgs = []string{"branch", "--show-current"}
	case "log":
		gitArgs = []string{"log", "-n", "10", "--oneline"}
	case "diff":
		gitArgs = []string{"diff", "--stat"}
	default:
		return fmt.Errorf("git subcommand %q is not supported (use status, branch, log, or diff)", sub)
	}
	_, err = rt.RunCommand(ctx, cfg.RepoRoot, nil, stdout, gitBin, gitArgs...)
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "git %s failed\n", sub)
		return err
	}
	return nil
}

func runAPI(_ *config.Config, args []string, stdout, _ io.Writer) error {
	fs := flag.NewFlagSet("api", flag.ContinueOnError)
	fs.SetOutput(io.Discard)
	addr := fs.String("addr", "http://127.0.0.1:8788", "loopback dialtone API base URL")
	endpoint := fs.String("path", "/api/boot-status", "GET endpoint path")
	timeout := fs.Duration("timeout", 5*time.Second, "HTTP request timeout")
	if err := fs.Parse(args); err != nil {
		return err
	}
	if fs.NArg() > 0 {
		*endpoint = fs.Arg(0)
	}
	base, err := url.Parse(*addr)
	if err != nil {
		return fmt.Errorf("parse --addr: %w", err)
	}
	host := base.Hostname()
	if host != "127.0.0.1" && host != "localhost" && host != "::1" {
		return fmt.Errorf("api command only allows loopback addresses (got %q)", host)
	}
	ep := *endpoint
	if !strings.HasPrefix(ep, "/") {
		ep = "/" + ep
	}
	target := strings.TrimRight(*addr, "/") + ep
	client := &http.Client{Timeout: *timeout}
	resp, err := client.Get(target)
	if err != nil {
		return fmt.Errorf("GET %s: %w", target, err)
	}
	defer resp.Body.Close()
	body, err := io.ReadAll(io.LimitReader(resp.Body, 4<<20))
	if err != nil {
		return fmt.Errorf("read response: %w", err)
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return fmt.Errorf("GET %s returned HTTP %d: %s", target, resp.StatusCode, strings.TrimSpace(string(body)))
	}
	_, _ = stdout.Write(body)
	if len(body) > 0 && body[len(body)-1] != '\n' {
		_, _ = stdout.Write([]byte{'\n'})
	}
	return nil
}

func runRuntimePassthrough(cfg *config.Config, args []string, stdout, stderr io.Writer) error {
	bin := rt.FindExistingBinary(cfg.RepoRoot, cfg.Manifest.RuntimeBinary)
	if bin == "" {
		return errors.New("runtime binary not built yet; run 'dialtone build' first")
	}
	if len(args) > 0 && args[0] == "--" {
		args = args[1:]
	}
	ctx := context.Background()
	_, err := rt.RunCommand(ctx, cfg.RepoRoot, os.Environ(), stdout, bin, args...)
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "runtime command failed\n")
	}
	return err
}
