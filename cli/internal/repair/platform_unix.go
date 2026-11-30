//go:build !windows

package repair

import (
	"context"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
	"syscall"
	"time"
)

func canOpenLogForAppendLocal(logPath string) bool {
	if strings.TrimSpace(logPath) == "" {
		return true
	}
	if _, err := os.Stat(logPath); os.IsNotExist(err) {
		return true
	}
	f, err := os.OpenFile(logPath, os.O_WRONLY|os.O_APPEND, 0)
	if err != nil {
		return false
	}
	_ = f.Close()
	return true
}

func findLogHoldersLocal(ctx context.Context, logPath string) ([]ProcessInfo, error) {
	if strings.TrimSpace(logPath) == "" {
		return nil, nil
	}
	if _, err := os.Stat(logPath); err != nil {
		return nil, nil
	}
	if runtime.GOOS == "linux" {
		if holders := scanProcHolders(logPath); len(holders) > 0 {
			return holders, nil
		}
	}
	return lsofHolders(ctx, logPath)
}

func scanProcHolders(logPath string) []ProcessInfo {
	targetInfo, err := os.Stat(logPath)
	if err != nil {
		return nil
	}
	absTarget, _ := filepath.Abs(logPath)
	entries, err := os.ReadDir("/proc")
	if err != nil {
		return nil
	}
	var out []ProcessInfo
	for _, entry := range entries {
		if !entry.IsDir() {
			continue
		}
		pid, err := strconv.Atoi(entry.Name())
		if err != nil || pid <= 0 {
			continue
		}
		fdDir := filepath.Join("/proc", entry.Name(), "fd")
		fds, err := os.ReadDir(fdDir)
		if err != nil {
			continue
		}
		matched := false
		for _, fd := range fds {
			link, err := os.Readlink(filepath.Join(fdDir, fd.Name()))
			if err != nil {
				continue
			}
			cleanLink := strings.TrimSuffix(link, " (deleted)")
			if cleanLink == absTarget || cleanLink == logPath {
				matched = true
				break
			}
			if fi, err := os.Stat(filepath.Join(fdDir, fd.Name())); err == nil && os.SameFile(fi, targetInfo) {
				matched = true
				break
			}
		}
		if !matched {
			continue
		}
		out = append(out, readUnixProcMeta(context.Background(), pid))
	}
	return out
}

func lsofHolders(ctx context.Context, logPath string) ([]ProcessInfo, error) {
	lsofPath, err := exec.LookPath("lsof")
	if err != nil {
		// Fallback to fuser if lsof is unavailable.
		fuserPath, ferr := exec.LookPath("fuser")
		if ferr != nil {
			return nil, nil
		}
		out, _ := exec.CommandContext(ctx, fuserPath, logPath).CombinedOutput()
		var holders []ProcessInfo
		seen := map[int]bool{}
		for _, f := range strings.Fields(string(out)) {
			clean := strings.TrimRight(f, "cmrwe")
			if pid, err := strconv.Atoi(clean); err == nil && pid > 0 && !seen[pid] {
				seen[pid] = true
				holders = append(holders, readUnixProcMeta(ctx, pid))
			}
		}
		return holders, nil
	}
	out, _ := exec.CommandContext(ctx, lsofPath, "-F", "p", "--", logPath).Output()
	var holders []ProcessInfo
	seen := map[int]bool{}
	for _, line := range strings.Split(string(out), "\n") {
		if strings.HasPrefix(line, "p") {
			if pid, err := strconv.Atoi(strings.TrimSpace(line[1:])); err == nil && pid > 0 && !seen[pid] {
				seen[pid] = true
				holders = append(holders, readUnixProcMeta(ctx, pid))
			}
		}
	}
	return holders, nil
}

func readUnixProcMeta(ctx context.Context, pid int) ProcessInfo {
	p := ProcessInfo{PID: pid}
	pidStr := strconv.Itoa(pid)
	if out, err := exec.CommandContext(ctx, "ps", "-p", pidStr, "-o", "comm=").Output(); err == nil {
		p.Name = filepath.Base(strings.TrimSpace(string(out)))
	}
	if out, err := exec.CommandContext(ctx, "ps", "-p", pidStr, "-o", "lstart=").Output(); err == nil {
		p.StartTime = strings.TrimSpace(string(out))
	}
	if out, err := exec.CommandContext(ctx, "ps", "-p", pidStr, "-o", "args=").Output(); err == nil {
		p.CommandLine = strings.TrimSpace(string(out))
	}
	if runtime.GOOS == "linux" {
		if cwd, err := os.Readlink(filepath.Join("/proc", pidStr, "cwd")); err == nil {
			p.WorkingDir = cwd
		}
	} else if lsofPath, err := exec.LookPath("lsof"); err == nil {
		if out, err := exec.CommandContext(ctx, lsofPath, "-a", "-p", pidStr, "-d", "cwd", "-Fn").Output(); err == nil {
			for _, line := range strings.Split(string(out), "\n") {
				if strings.HasPrefix(line, "n") {
					p.WorkingDir = strings.TrimSpace(line[1:])
					break
				}
			}
		}
	}
	p.RedactedCommandLine = RedactSecrets(p.CommandLine)
	if p.WorkingDir == "" {
		p.WorkingDir = InferWorkingDir(p)
	}
	return p
}

func inspectLocalOS(ctx context.Context, stateDir string, snap *NodeSnapshot) {
	snap.TargetOS = runtime.GOOS
	home, _ := os.UserHomeDir()
	if runtime.GOOS == "darwin" {
		plistPath := filepath.Join(home, "Library", "LaunchAgents", "com.timcash.dialtone.plist")
		if b, err := os.ReadFile(plistPath); err == nil {
			snap.SupervisorKind = "launchd"
			snap.SupervisorPath = plistPath
			snap.SupervisorRunning = true
			if parsed := ParseLogPathFromLaunchdPlist(string(b)); parsed != "" {
				snap.LogPath = parsed
			}
		}
	} else {
		unitPath := filepath.Join(home, ".config", "systemd", "user", "dialtone.service")
		if _, err := os.Stat(unitPath); err == nil {
			snap.SupervisorKind = "systemd-user"
			snap.SupervisorPath = unitPath
			if out, err := exec.CommandContext(ctx, "systemctl", "--user", "is-enabled", "dialtone.service").Output(); err == nil && strings.Contains(string(out), "enabled") {
				snap.SupervisorRunning = true
			}
		}
	}
	if snap.LogPath == "" {
		snap.LogPath = filepath.Join(stateDir, "daemon.log")
	}

	if out, err := exec.CommandContext(ctx, "ps", "-axo", "pid=,args=").Output(); err == nil {
		for _, line := range strings.Split(string(out), "\n") {
			fields := strings.Fields(line)
			if len(fields) < 2 {
				continue
			}
			pid, err := strconv.Atoi(fields[0])
			if err != nil || pid == os.Getpid() {
				continue
			}
			cmdLine := strings.Join(fields[1:], " ")
			base := filepath.Base(fields[1])
			if base == "dialtone" && strings.Contains(cmdLine, " up") {
				snap.NodeRunning = true
				snap.RunningDialtonePIDs = append(snap.RunningDialtonePIDs, pid)
			}
		}
	}

	snap.LogOpenableForAppend = canOpenLogForAppendLocal(snap.LogPath)
	if holders, err := findLogHoldersLocal(ctx, snap.LogPath); err == nil {
		snap.LogHolders = holders
	}
}

func stopPIDLocal(pid int) error {
	if err := syscall.Kill(pid, syscall.SIGTERM); err != nil && err != syscall.ESRCH {
		return fmt.Errorf("SIGTERM pid %d: %w", pid, err)
	}
	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		if err := syscall.Kill(pid, 0); err == syscall.ESRCH {
			return nil
		}
		time.Sleep(100 * time.Millisecond)
	}
	if err := syscall.Kill(pid, syscall.SIGKILL); err != nil && err != syscall.ESRCH {
		return fmt.Errorf("SIGKILL pid %d: %w", pid, err)
	}
	return nil
}

func startServiceLocal(ctx context.Context, _ string, supervisorPath string) error {
	if runtime.GOOS == "darwin" {
		uidOut, err := exec.CommandContext(ctx, "id", "-u").Output()
		if err != nil {
			return fmt.Errorf("id -u: %w", err)
		}
		uid := strings.TrimSpace(string(uidOut))
		domain := "gui/" + uid
		if exec.CommandContext(ctx, "launchctl", "kickstart", "-k", domain+"/com.timcash.dialtone").Run() == nil {
			return nil
		}
		plist := supervisorPath
		if plist == "" {
			home, _ := os.UserHomeDir()
			plist = filepath.Join(home, "Library", "LaunchAgents", "com.timcash.dialtone.plist")
		}
		out, err := exec.CommandContext(ctx, "launchctl", "bootstrap", domain, plist).CombinedOutput()
		if err != nil {
			return fmt.Errorf("launchctl bootstrap failed: %w (%s)", err, strings.TrimSpace(string(out)))
		}
		return nil
	}
	_ = exec.CommandContext(ctx, "systemctl", "--user", "daemon-reload").Run()
	out, err := exec.CommandContext(ctx, "systemctl", "--user", "restart", "dialtone.service").CombinedOutput()
	if err != nil {
		return fmt.Errorf("systemctl --user restart dialtone.service failed: %w (%s)", err, strings.TrimSpace(string(out)))
	}
	return nil
}

func relaunchDetachedLocal(_ context.Context, spec RelaunchSpec) (int, error) {
	if strings.TrimSpace(spec.Executable) == "" {
		return 0, fmt.Errorf("cannot relaunch pid %d: empty executable", spec.Process.PID)
	}
	devNull, err := os.OpenFile(os.DevNull, os.O_RDWR, 0)
	if err != nil {
		return 0, fmt.Errorf("open %s: %w", os.DevNull, err)
	}
	defer devNull.Close()

	cmd := exec.Command(spec.Executable, spec.Args...)
	if strings.TrimSpace(spec.WorkingDir) != "" {
		cmd.Dir = spec.WorkingDir
	}
	cmd.Stdin = devNull
	cmd.Stdout = devNull
	cmd.Stderr = devNull
	cmd.SysProcAttr = &syscall.SysProcAttr{Setsid: true}
	if err := cmd.Start(); err != nil {
		return 0, fmt.Errorf("start detached %s: %w", spec.Executable, err)
	}
	pid := cmd.Process.Pid
	_ = cmd.Process.Release()
	return pid, nil
}
