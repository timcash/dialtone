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
	"github.com/timcash/dialtone/cli/internal/logs"
	rt "github.com/timcash/dialtone/cli/internal/runtime"
)

func runTest(cfg *config.Config, args []string, stdout, _ io.Writer) error {
	fs := flag.NewFlagSet("test", flag.ContinueOnError)
	fs.SetOutput(io.Discard)
	only := fs.String("only", "", "comma-separated subset of steps: xtask,rust,installers,go,lint")
	asJSON := fs.Bool("json", false, "output JSON summary")
	if err := fs.Parse(args); err != nil {
		return err
	}

	selected := parseTestSelection(*only)
	rec, err := logs.NewRecorder(cfg.LogsDir(), "test")
	if err != nil {
		return err
	}

	streamOut := stdout
	if *asJSON {
		streamOut = nil
	}

	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Minute)
	defer cancel()

	allPassed := true
	var failures []string

	runStep := func(id, dir string, extraEnv []string, bin string, cmdArgs ...string) {
		if !*asJSON {
			_, _ = fmt.Fprintf(stdout, "==> [%s] %s %s\n", id, filepath.Base(bin), strings.Join(cmdArgs, " "))
		}
		res, cmdErr := rt.RunCommand(ctx, dir, extraEnv, streamOut, bin, cmdArgs...)
		stepRec, logErr := rec.WriteStepLog(id, res.Command, res.Output, res.ExitCode, res.Duration, cmdErr)
		if logErr != nil {
			allPassed = false
			failures = append(failures, fmt.Sprintf("%s: write log: %v", id, logErr))
			return
		}
		if cmdErr != nil || res.ExitCode != 0 {
			allPassed = false
			failures = append(failures, fmt.Sprintf("%s failed (exit %d, see logs/%s)", id, res.ExitCode, stepRec.LogFile))
		} else if !*asJSON {
			_, _ = fmt.Fprintf(stdout, "PASS [%s] (%dms, logs/%s)\n", id, stepRec.DurationMs, stepRec.LogFile)
		}
	}

	cargoBin, cargoErr := rt.LookupTool("cargo")
	goBin, goErr := rt.LookupTool("go")

	if selected["lint"] {
		if cargoErr != nil {
			allPassed = false
			failures = append(failures, fmt.Sprintf("lint: %v", cargoErr))
			_, _ = rec.WriteStepLog("lint", "cargo run -q -p xtask -- test --here --only lint", cargoErr.Error()+"\n", 1, 0, cargoErr)
		} else {
			runStep("lint", cfg.RuntimeDir(), nil, cargoBin, "run", "-q", "-p", "xtask", "--", "test", "--here", "--only", "lint")
		}
	}

	if selected["xtask"] {
		if cargoErr != nil {
			allPassed = false
			failures = append(failures, fmt.Sprintf("xtask-suite: %v", cargoErr))
			_, _ = rec.WriteStepLog("xtask-suite", "cargo run -q -p xtask -- test --here --only suite", cargoErr.Error()+"\n", 1, 0, cargoErr)
		} else {
			// Exercises xtask itself and runs the full `cargo test --workspace` suite.
			runStep("xtask-suite", cfg.RuntimeDir(), nil, cargoBin, "run", "-q", "-p", "xtask", "--", "test", "--here", "--only", "suite")
		}
	} else if selected["rust"] {
		if cargoErr != nil {
			allPassed = false
			failures = append(failures, fmt.Sprintf("rust-suite: %v", cargoErr))
			_, _ = rec.WriteStepLog("rust-suite", "cargo test --workspace", cargoErr.Error()+"\n", 1, 0, cargoErr)
		} else {
			runStep("rust-suite", cfg.RuntimeDir(), nil, cargoBin, "test", "--workspace")
		}
	}

	if selected["installers"] {
		pyBin, pyPrefix, pyErr := rt.LookupPython()
		if pyErr != nil {
			allPassed = false
			failures = append(failures, fmt.Sprintf("installers: %v", pyErr))
			_, _ = rec.WriteStepLog("installers", "python3 tests/installers.py", pyErr.Error()+"\n", 1, 0, pyErr)
		} else {
			pyArgs := append([]string{}, pyPrefix...)
			pyArgs = append(pyArgs, filepath.Join("tests", "installers.py"))
			if runtime.GOOS == "windows" {
				if _, err := rt.LookupTool("pwsh"); err != nil {
					pyArgs = append(pyArgs, "--powershell", "powershell")
				}
			}
			runStep("installers", cfg.RuntimeDir(), nil, pyBin, pyArgs...)
		}
	}

	if selected["go"] {
		if os.Getenv("DIALTONE_CLI_NESTED_TEST") == "1" {
			_, _ = rec.WriteStepLog("go-cli", "go test ./... (skipped nested)", "skipped inside nested go test\n", 0, 0, nil)
		} else if goErr != nil {
			allPassed = false
			failures = append(failures, fmt.Sprintf("go-cli: %v", goErr))
			_, _ = rec.WriteStepLog("go-cli", "go test ./...", goErr.Error()+"\n", 1, 0, goErr)
		} else {
			runStep("go-cli", cfg.CLIDir(), []string{"DIALTONE_CLI_NESTED_TEST=1"}, goBin, "test", "-v", "./...")
		}
	}

	if err := rec.Finish(allPassed); err != nil {
		return err
	}

	if *asJSON {
		enc := json.NewEncoder(stdout)
		enc.SetIndent("", "  ")
		_ = enc.Encode(rec.State)
	} else {
		_, _ = fmt.Fprintf(stdout, "Test logs written under %s/ (state.json, %s.json)\n", cfg.Manifest.LogsDir, rec.State.RunID)
	}

	if !allPassed {
		return fmt.Errorf("test run failed: %s", strings.Join(failures, "; "))
	}
	return nil
}

func parseTestSelection(only string) map[string]bool {
	selected := map[string]bool{
		"xtask":      true,
		"installers": true,
		"go":         true,
	}
	if strings.TrimSpace(only) == "" {
		return selected
	}
	selected = map[string]bool{}
	for _, part := range strings.Split(only, ",") {
		p := strings.ToLower(strings.TrimSpace(part))
		if p != "" {
			selected[p] = true
		}
	}
	return selected
}
