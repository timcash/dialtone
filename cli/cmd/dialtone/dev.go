package main

import (
	"context"
	"errors"
	"flag"
	"fmt"
	"io"
	"os"
	"os/exec"
	"os/signal"
	"path/filepath"
	"runtime"
	"syscall"
	"time"

	"github.com/timcash/dialtone/cli/internal/config"
	rt "github.com/timcash/dialtone/cli/internal/runtime"
)

func runDev(cfg *config.Config, args []string, stdout, stderr io.Writer) error {
	fs := flag.NewFlagSet("dev", flag.ContinueOnError)
	fs.SetOutput(io.Discard)
	listen := fs.String("listen", "127.0.0.1:0", "loopback HUD/API listen address (default: ephemeral 127.0.0.1 port)")
	stateDir := fs.String("state-dir", "", "isolated DIALTONE_STATE_DIR (default: temporary directory cleaned up on exit)")
	duration := fs.Duration("duration", 0, "optional duration after readiness before clean shutdown")
	once := fs.Bool("once", false, "pass --once to dialtone up")
	noBuild := fs.Bool("no-build", false, "do not build if the Rust runtime binary is missing")
	if err := fs.Parse(args); err != nil {
		return err
	}

	addr, err := rt.PickLoopbackAddr(*listen)
	if err != nil {
		return err
	}

	binPath := rt.FindExistingBinary(cfg.RepoRoot, cfg.Manifest.RuntimeBinary)
	if binPath == "" {
		if *noBuild {
			return errors.New("dialtone runtime binary not found; run 'dialtone build' first")
		}
		cargoBin, err := rt.LookupTool("cargo")
		if err != nil {
			return err
		}
		_, _ = fmt.Fprintf(stdout, "==> Building Rust runtime binary for dev\n")
		ctx, cancel := context.WithTimeout(context.Background(), 20*time.Minute)
		res, buildErr := rt.RunCommand(ctx, cfg.RuntimeDir(), nil, stdout, cargoBin, "build", "-p", cfg.Manifest.RuntimeBinary)
		cancel()
		if buildErr != nil {
			return fmt.Errorf("cargo build failed (exit %d): %w", res.ExitCode, buildErr)
		}
		binPath = rt.FindExistingBinary(cfg.RepoRoot, cfg.Manifest.RuntimeBinary)
		if binPath == "" {
			return errors.New("cargo build succeeded but dialtone binary was not found")
		}
	}

	cleanupState := false
	resolvedState := *stateDir
	if resolvedState == "" {
		tmp, err := os.MkdirTemp("", "dialtone-dev-*")
		if err != nil {
			return fmt.Errorf("create temp state dir: %w", err)
		}
		resolvedState = tmp
		cleanupState = true
	}
	if cleanupState {
		defer removeDirRetry(resolvedState)
	}

	cmdArgs := []string{"up", "--listen", addr, "--private-mesh"}
	if *once {
		cmdArgs = append(cmdArgs, "--once")
	}

	cmd := exec.Command(binPath, cmdArgs...)
	cmd.Dir = cfg.RepoRoot
	extraEnv := []string{
		"DIALTONE_STATE_DIR=" + resolvedState,
	}
	if siteDir := cfg.SiteDir(); siteDir != "" {
		extraEnv = append(extraEnv, "DIALTONE_HUD_DIR="+siteDir)
	}
	cmd.Env = rt.AugmentedEnv(extraEnv)
	cmd.Stdout = stdout
	cmd.Stderr = stderr

	if err := cmd.Start(); err != nil {
		return fmt.Errorf("start dialtone runtime (%s): %w", binPath, err)
	}

	waitCh := make(chan error, 1)
	go func() {
		waitCh <- cmd.Wait()
	}()

	if *once {
		return <-waitCh
	}

	readyCtx, readyCancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer readyCancel()

	readyURL := fmt.Sprintf("http://%s/api/boot-status", addr)
	readyErrCh := make(chan error, 1)
	go func() {
		readyErrCh <- rt.WaitHTTPReady(readyCtx, readyURL)
	}()

	select {
	case err := <-waitCh:
		return fmt.Errorf("dialtone runtime exited before becoming ready: %w", err)
	case err := <-readyErrCh:
		if err != nil {
			stopChild(cmd, waitCh)
			return err
		}
	}

	_, _ = fmt.Fprintf(stdout, "dialtone dev ready on http://%s (state=%s)\n", addr, resolvedState)

	sigCh := make(chan os.Signal, 2)
	signal.Notify(sigCh, os.Interrupt, syscall.SIGTERM)
	defer signal.Stop(sigCh)

	var timerCh <-chan time.Time
	if *duration > 0 {
		t := time.NewTimer(*duration)
		defer t.Stop()
		timerCh = t.C
	}

	select {
	case err := <-waitCh:
		if err != nil {
			return fmt.Errorf("dialtone runtime exited unexpectedly: %w", err)
		}
		return nil
	case <-sigCh:
		_, _ = fmt.Fprintf(stdout, "stopping dialtone dev on http://%s\n", addr)
		stopChild(cmd, waitCh)
		_, _ = fmt.Fprintf(stdout, "dialtone dev stopped cleanly\n")
		return nil
	case <-timerCh:
		_, _ = fmt.Fprintf(stdout, "stopping dialtone dev on http://%s after %s\n", addr, duration.String())
		stopChild(cmd, waitCh)
		_, _ = fmt.Fprintf(stdout, "dialtone dev stopped cleanly\n")
		return nil
	}
}

func stopChild(cmd *exec.Cmd, waitCh <-chan error) {
	if cmd == nil || cmd.Process == nil {
		return
	}
	if runtime.GOOS == "windows" {
		_ = cmd.Process.Kill()
	} else {
		_ = cmd.Process.Signal(os.Interrupt)
	}
	select {
	case <-waitCh:
		return
	case <-time.After(5 * time.Second):
		_ = cmd.Process.Kill()
		select {
		case <-waitCh:
		case <-time.After(3 * time.Second):
		}
	}
}

func removeDirRetry(dir string) {
	for i := 0; i < 8; i++ {
		if err := os.RemoveAll(dir); err == nil {
			return
		}
		if _, err := os.Stat(filepath.Clean(dir)); os.IsNotExist(err) {
			return
		}
		time.Sleep(200 * time.Millisecond)
	}
}
