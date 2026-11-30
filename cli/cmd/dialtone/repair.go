package main

import (
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"strings"
	"time"

	"github.com/timcash/dialtone/cli/internal/config"
	"github.com/timcash/dialtone/cli/internal/repair"
)

// newRepairExecutor is overridable in tests.
var newRepairExecutor = func(repoRoot string) repair.Executor {
	return repair.NewLiveExecutor(repoRoot)
}

func runRepair(cfg *config.Config, args []string, stdout, stderr io.Writer) error {
	if len(args) == 0 || args[0] == "help" || args[0] == "-h" || args[0] == "--help" {
		_, _ = io.WriteString(stdout, `Usage:
  dialtone repair update [--node <name>] [--dry-run] [--json]

Subcommands:
  update    Detect and repair a stuck self-update (log holders, supervisor restart, detached app relaunch)

Exit codes:
  0  healthy or repaired
  1  repair failed
  2  stuck update detected (dry-run; no changes made)
`)
		return nil
	}

	sub := args[0]
	rest := args[1:]
	switch sub {
	case "update":
		return runRepairUpdate(cfg, rest, stdout, stderr)
	default:
		return fmt.Errorf("unknown repair subcommand %q (expected 'update')", sub)
	}
}

func runRepairUpdate(cfg *config.Config, args []string, stdout, _ io.Writer) error {
	fs := flag.NewFlagSet("repair update", flag.ContinueOnError)
	fs.SetOutput(io.Discard)
	node := fs.String("node", "", "target node name (runs locally when omitted or local; uses dialtone exec for peers)")
	dryRun := fs.Bool("dry-run", false, "print the repair plan and change nothing (exit 2 if stuck, 0 if healthy)")
	asJSON := fs.Bool("json", false, "output structured JSON report")
	if err := fs.Parse(args); err != nil {
		return err
	}
	if strings.TrimSpace(*node) == "" && fs.NArg() > 0 {
		*node = fs.Arg(0)
	}

	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
	defer cancel()

	executor := newRepairExecutor(cfg.RepoRoot)
	rep, code := repair.RunUpdate(ctx, executor, repair.RunOptions{
		Node:   strings.TrimSpace(*node),
		DryRun: *dryRun,
	})

	if *asJSON {
		enc := json.NewEncoder(stdout)
		enc.SetIndent("", "  ")
		_ = enc.Encode(rep)
	} else {
		_, _ = io.WriteString(stdout, repair.FormatPlan(rep))
	}

	if code == 0 {
		return nil
	}
	if code == 2 {
		return &exitCodeError{code: 2}
	}
	if rep.Error != "" {
		return &exitCodeError{code: code, err: errors.New(rep.Error)}
	}
	return &exitCodeError{code: code}
}
