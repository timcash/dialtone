package main

import (
	"context"
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"os"
	"strings"
	"time"

	"github.com/timcash/dialtone/cli/internal/config"
	"github.com/timcash/dialtone/cli/internal/pathdoctor"
	"github.com/timcash/dialtone/cli/internal/repair"
)

var newPathDoctorStore = pathdoctor.NewOSStore

const doctorUsageText = `Usage:
  dialtone doctor [--node <name>] [--json]
  dialtone doctor path [--fix] [--dry-run] [--json]

Subcommands:
  path       Check known tool folders against User PATH and process PATH (Windows --fix appends missing folders to HKCU\Environment)
`

const doctorPathUsageText = `Usage:
  dialtone doctor path [--fix] [--dry-run] [--json]

Flags:
  --fix      On Windows, back up HKCU\Environment Path and append missing existing tool folders as REG_EXPAND_SZ
  --dry-run  Print the planned User PATH change without writing a backup or modifying the registry
  --json     Output structured JSON report
`

type doctorCheck struct {
	Name       string `json:"name"`
	OK         bool   `json:"ok"`
	Detail     string `json:"detail"`
	Suggestion string `json:"suggestion,omitempty"`
}

type doctorReport struct {
	Schema     string        `json:"schema"`
	Node       string        `json:"node"`
	TargetOS   string        `json:"target_os"`
	Remote     bool          `json:"remote"`
	Healthy    bool          `json:"healthy"`
	Version    string        `json:"version,omitempty"`
	Checks     []doctorCheck `json:"checks"`
	Suggestion string        `json:"suggestion,omitempty"`
}

func runDoctor(cfg *config.Config, args []string, stdout, stderr io.Writer) error {
	if len(args) > 0 && args[0] == "path" {
		return runDoctorPath(args[1:], stdout, stderr)
	}
	if isHelpArg(args) {
		_, _ = io.WriteString(stdout, doctorUsageText)
		return nil
	}
	fs := flag.NewFlagSet("doctor", flag.ContinueOnError)
	fs.SetOutput(io.Discard)
	node := fs.String("node", "", "target node name (defaults to local node)")
	asJSON := fs.Bool("json", false, "output structured JSON report")
	if err := fs.Parse(args); err != nil {
		return err
	}
	if strings.TrimSpace(*node) == "" && fs.NArg() > 0 {
		*node = fs.Arg(0)
	}

	ctx, cancel := context.WithTimeout(context.Background(), 45*time.Second)
	defer cancel()

	executor := newRepairExecutor(cfg.RepoRoot)
	snap, isRemote, err := executor.Inspect(ctx, strings.TrimSpace(*node))
	if err != nil {
		return fmt.Errorf("doctor inspect failed: %w", err)
	}

	plan := repair.Evaluate(snap, os.Getpid())
	targetNode := snap.Node
	if targetNode == "" {
		targetNode = strings.TrimSpace(*node)
	}
	repairCmd := fmt.Sprintf("dialtone repair update --node %s", targetNode)
	if targetNode == "" {
		repairCmd = "dialtone repair update"
	}

	var checks []doctorCheck
	checks = append(checks, doctorCheck{
		Name:   "node_process",
		OK:     snap.NodeRunning,
		Detail: fmt.Sprintf("running=%v version=%s", snap.NodeRunning, snap.RunningVersion),
	})

	if plan.Healthy {
		v := snap.RunningVersion
		if v == "" {
			v = snap.StagedVersion
		}
		checks = append(checks, doctorCheck{
			Name:   "update_state",
			OK:     true,
			Detail: fmt.Sprintf("healthy, version %s", v),
		})
	} else {
		checks = append(checks, doctorCheck{
			Name:       "update_state",
			OK:         false,
			Detail:     "stuck update: " + strings.Join(plan.Reasons, "; "),
			Suggestion: repairCmd + " --dry-run (then " + repairCmd + ")",
		})
	}

	peerDetail := snap.PeerDetail
	if peerDetail == "" {
		if snap.PeerSeen {
			peerDetail = "seen by peers"
		} else {
			peerDetail = "no live peer beat confirmed"
		}
	}
	checks = append(checks, doctorCheck{
		Name:   "peers",
		OK:     snap.PeerSeen,
		Detail: peerDetail,
	})

	healthy := true
	suggestion := ""
	for _, c := range checks {
		if !c.OK {
			healthy = false
			if suggestion == "" && c.Suggestion != "" {
				suggestion = c.Suggestion
			}
		}
	}

	ver := snap.RunningVersion
	if ver == "" {
		ver = snap.StagedVersion
	}
	rep := doctorReport{
		Schema:     "dialtone.doctor.v1",
		Node:       targetNode,
		TargetOS:   snap.TargetOS,
		Remote:     isRemote,
		Healthy:    healthy,
		Version:    ver,
		Checks:     checks,
		Suggestion: suggestion,
	}

	if *asJSON {
		enc := json.NewEncoder(stdout)
		enc.SetIndent("", "  ")
		_ = enc.Encode(rep)
	} else {
		statusWord := "healthy"
		if !healthy {
			statusWord = "unhealthy"
		}
		_, _ = fmt.Fprintf(stdout, "doctor node=%s os=%s status=%s version=%s\n", rep.Node, rep.TargetOS, statusWord, rep.Version)
		for _, c := range checks {
			tag := "PASS"
			if !c.OK {
				tag = "FAIL"
			}
			_, _ = fmt.Fprintf(stdout, "  [%s] %-14s %s\n", tag, c.Name, c.Detail)
			if c.Suggestion != "" {
				_, _ = fmt.Fprintf(stdout, "         fix: %s\n", c.Suggestion)
			}
		}
	}

	if !healthy {
		return &exitCodeError{code: 1}
	}
	return nil
}

func runDoctorPath(args []string, stdout, _ io.Writer) error {
	if isHelpArg(args) {
		_, _ = io.WriteString(stdout, doctorPathUsageText)
		return nil
	}
	fs := flag.NewFlagSet("doctor path", flag.ContinueOnError)
	fs.SetOutput(io.Discard)
	fix := fs.Bool("fix", false, "append missing existing tool folders to Windows User PATH (HKCU\\Environment)")
	dryRun := fs.Bool("dry-run", false, "print planned User PATH changes without modifying anything")
	asJSON := fs.Bool("json", false, "output structured JSON report")
	if err := parseFlexibleFlags(fs, args); err != nil {
		return err
	}
	if fs.NArg() > 0 {
		return fmt.Errorf("unexpected arguments for 'doctor path': %s", strings.Join(fs.Args(), " "))
	}

	rep, err := pathdoctor.Run(newPathDoctorStore(), pathdoctor.Options{
		Fix:    *fix,
		DryRun: *dryRun,
	})
	if err != nil {
		return err
	}
	if *asJSON {
		enc := json.NewEncoder(stdout)
		enc.SetIndent("", "  ")
		return enc.Encode(rep)
	}
	pathdoctor.FormatReport(stdout, rep)
	return nil
}
