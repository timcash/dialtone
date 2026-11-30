package repair

import (
	"encoding/json"
	"fmt"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
)

// ParseUpdateJSON decodes ~/.dialtone/update.json.
func ParseUpdateJSON(data []byte) (UpdateState, error) {
	var st UpdateState
	if len(strings.TrimSpace(string(data))) == 0 {
		return st, nil
	}
	if err := json.Unmarshal(data, &st); err != nil {
		return st, fmt.Errorf("parse update.json: %w", err)
	}
	return st, nil
}

// ParseVersion parses "0.6.1" or "v0.6.1-rc1" into numeric semver parts.
func ParseVersion(raw string) (uint64, uint64, uint64, bool) {
	s := strings.TrimSpace(raw)
	s = strings.TrimPrefix(s, "dialtone ")
	s = strings.TrimSpace(s)
	s = strings.TrimPrefix(s, "v")
	if idx := strings.IndexAny(s, "-+ \t\r\n"); idx >= 0 {
		s = s[:idx]
	}
	parts := strings.Split(s, ".")
	if len(parts) != 3 {
		return 0, 0, 0, false
	}
	maj, err1 := strconv.ParseUint(parts[0], 10, 64)
	min, err2 := strconv.ParseUint(parts[1], 10, 64)
	pat, err3 := strconv.ParseUint(parts[2], 10, 64)
	if err1 != nil || err2 != nil || err3 != nil {
		return 0, 0, 0, false
	}
	return maj, min, pat, true
}

// VersionNewer reports whether candidate is numerically greater than current.
func VersionNewer(candidate, current string) bool {
	cMaj, cMin, cPat, ok1 := ParseVersion(candidate)
	rMaj, rMin, rPat, ok2 := ParseVersion(current)
	if !ok1 || !ok2 {
		return false
	}
	if cMaj != rMaj {
		return cMaj > rMaj
	}
	if cMin != rMin {
		return cMin > rMin
	}
	return cPat > rPat
}

// ParseDialtoneVersionOutput extracts a clean semver string from `dialtone --version`.
func ParseDialtoneVersionOutput(out string) string {
	for _, line := range strings.Split(strings.ReplaceAll(out, "\r\n", "\n"), "\n") {
		line = strings.TrimSpace(line)
		if line == "" {
			continue
		}
		fields := strings.Fields(line)
		for _, f := range fields {
			if maj, min, pat, ok := ParseVersion(f); ok {
				return fmt.Sprintf("%d.%d.%d", maj, min, pat)
			}
		}
	}
	return ""
}

// ParseLogPathFromStartCmd extracts the log path redirected with `>>` in start-dialtone.cmd.
func ParseLogPathFromStartCmd(content string) string {
	reQuoted := regexp.MustCompile(`>>\s*"([^"]+)"`)
	if m := reQuoted.FindStringSubmatch(content); len(m) == 2 {
		return strings.TrimSpace(m[1])
	}
	reUnquoted := regexp.MustCompile(`>>\s*([^\s>&]+)`)
	if m := reUnquoted.FindStringSubmatch(content); len(m) == 2 {
		return strings.TrimSpace(m[1])
	}
	return ""
}

// ParseLogPathFromLaunchdPlist extracts StandardOutPath (or StandardErrorPath) from a macOS plist.
func ParseLogPathFromLaunchdPlist(content string) string {
	for _, key := range []string{"StandardOutPath", "StandardErrorPath"} {
		re := regexp.MustCompile(`(?s)<key>` + key + `</key>\s*<string>([^<]+)</string>`)
		if m := re.FindStringSubmatch(content); len(m) == 2 {
			return strings.TrimSpace(m[1])
		}
	}
	return ""
}

var (
	reFlagSecret      = regexp.MustCompile(`(?i)(--(?:api-token|gateway-token|token|secret|password|key|auth-token|access-token))(?:=|\s+)([^\s"']+|"[^"]*"|'[^']*')`)
	reEnvSecret       = regexp.MustCompile(`(?i)\b([A-Z0-9_]*(?:TOKEN|SECRET|PASSWORD|API_KEY|PRIVATE_KEY|AUTH_KEY|ACCESS_KEY))\s*=\s*([^\s"';]+|"[^"]*"|'[^']*')`)
	reBearer          = regexp.MustCompile(`(?i)(Bearer\s+)([A-Za-z0-9._\-+/=]+)`)
	reDialtoneSecret  = regexp.MustCompile(`\bdt-[A-Za-z0-9_\-]{8,}\b`)
	reGitHubToken     = regexp.MustCompile(`\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{12,}\b|\bgithub_pat_[A-Za-z0-9_]{12,}\b`)
	reGenericKeyValue = regexp.MustCompile(`(?i)\b(token|api_key|apikey|secret|password|passwd|auth)\s*=\s*([^\s&"';]+)`)
)

// RedactSecrets masks values that look like tokens, secrets, keys, or passwords.
func RedactSecrets(raw string) string {
	s := raw
	s = reFlagSecret.ReplaceAllString(s, "${1}=[REDACTED]")
	s = reEnvSecret.ReplaceAllString(s, "${1}=[REDACTED]")
	s = reBearer.ReplaceAllString(s, "${1}[REDACTED]")
	s = reDialtoneSecret.ReplaceAllString(s, "dt-[REDACTED]")
	s = reGitHubToken.ReplaceAllString(s, "[REDACTED_GH_TOKEN]")
	s = reGenericKeyValue.ReplaceAllString(s, "${1}=[REDACTED]")
	return s
}

func sanitizeProcess(p ProcessInfo) ProcessInfo {
	if p.RedactedCommandLine == "" && p.CommandLine != "" {
		p.RedactedCommandLine = RedactSecrets(p.CommandLine)
	} else if p.RedactedCommandLine != "" {
		p.RedactedCommandLine = RedactSecrets(p.RedactedCommandLine)
	}
	return p
}

// IsNeverStop enforces hard safety limits on processes that repair must never terminate.
func IsNeverStop(proc ProcessInfo, supervisorPIDs map[int]bool, selfPID int) (bool, string) {
	if proc.PID <= 1 {
		return true, "system PID <= 1"
	}
	if selfPID > 0 && proc.PID == selfPID {
		return true, "current dialtone repair process"
	}
	if supervisorPIDs[proc.PID] {
		return true, "dialtone supervisor process"
	}

	nameLower := strings.ToLower(strings.TrimSpace(proc.Name))
	cmdLower := strings.ToLower(proc.CommandLine)
	if cmdLower == "" {
		cmdLower = strings.ToLower(proc.RedactedCommandLine)
	}

	if strings.Contains(nameLower, "dialtone-task") || strings.Contains(cmdLower, "dialtone-task") {
		return true, "protected process: dialtone-task"
	}
	if strings.Contains(nameLower, "dialtone-agent") || strings.Contains(cmdLower, "dialtone-agent") {
		return true, "protected process: dialtone-agent"
	}
	if nameLower == "chrome" || nameLower == "chrome.exe" ||
		strings.Contains(nameLower, "google chrome") ||
		strings.Contains(cmdLower, `\chrome.exe`) ||
		strings.Contains(cmdLower, "/chrome") ||
		strings.Contains(cmdLower, "google chrome") {
		return true, "protected process: chrome"
	}
	if strings.Contains(nameLower, "simplerobotshow") || strings.Contains(cmdLower, "simplerobotshow") {
		return true, "protected process: SimpleRobotShow"
	}
	if strings.Contains(cmdLower, "start-dialtone.cmd") ||
		nameLower == "systemd" ||
		nameLower == "launchd" ||
		nameLower == "init" {
		return true, "protected process: supervisor loop or service manager"
	}
	return false, ""
}

// ClassifyRelaunch decides whether a stopped log holder is a long-running app to relaunch
// detached or a one-shot helper that should be skipped.
func ClassifyRelaunch(proc ProcessInfo) (bool, string) {
	nameLower := strings.ToLower(strings.TrimSpace(proc.Name))
	cmdRaw := proc.CommandLine
	if cmdRaw == "" {
		cmdRaw = proc.RedactedCommandLine
	}
	cmdLower := strings.ToLower(cmdRaw)

	if strings.TrimSpace(cmdRaw) == "" {
		return false, "no command line recorded"
	}

	// Explicit one-shot file/HTTP helpers and short-lived shell commands.
	oneShotPatterns := []struct {
		needle string
		reason string
	}{
		{"httplistener", "one-shot PowerShell HttpListener helper"},
		{"http.server", "one-shot Python http.server helper"},
		{"simplehttpserver", "one-shot SimpleHTTPServer helper"},
		{"start-sleep", "one-shot sleep helper"},
		{"timeout /t", "one-shot timeout helper"},
	}
	for _, pat := range oneShotPatterns {
		if strings.Contains(cmdLower, pat.needle) {
			return false, pat.reason
		}
	}

	if nameLower == "ping" || nameLower == "ping.exe" ||
		nameLower == "timeout" || nameLower == "timeout.exe" ||
		nameLower == "sleep" || nameLower == "curl" || nameLower == "curl.exe" ||
		nameLower == "wget" || nameLower == "tail" || nameLower == "cat" {
		return false, fmt.Sprintf("one-shot utility (%s)", proc.Name)
	}

	// Inline shell one-liners (`powershell -Command ...`, `cmd /c ...`, `bash -c ...`).
	if isShellName(nameLower) {
		if strings.Contains(cmdLower, " -command ") ||
			strings.Contains(cmdLower, " -c ") ||
			strings.Contains(cmdLower, " /c ") ||
			strings.Contains(cmdLower, " -encodedcommand ") ||
			strings.Contains(cmdLower, " -enc ") {
			return false, fmt.Sprintf("one-shot shell command (%s)", proc.Name)
		}
	}

	// Dialtone's own probe program script is restarted by dialtone's supervisor automatically.
	if strings.Contains(cmdLower, "probe-") && (strings.Contains(cmdLower, `\run\`) || strings.Contains(cmdLower, "/run/")) {
		return false, "dialtone supervised probe program (restarted by dialtone)"
	}

	return true, "long-running application"
}

func isShellName(nameLower string) bool {
	switch nameLower {
	case "powershell", "powershell.exe", "pwsh", "pwsh.exe",
		"cmd", "cmd.exe", "bash", "bash.exe", "sh", "zsh",
		"windows command processor", "windows powershell":
		return true
	default:
		return false
	}
}

// SplitCommandLine parses a Windows or POSIX command line into executable and args,
// preserving quoted paths containing spaces.
func SplitCommandLine(cmdLine string) (string, []string) {
	var tokens []string
	var cur strings.Builder
	inSingle := false
	inDouble := false
	hasToken := false

	for i := 0; i < len(cmdLine); i++ {
		ch := cmdLine[i]
		switch {
		case ch == '"' && !inSingle:
			inDouble = !inDouble
			hasToken = true
		case ch == '\'' && !inDouble:
			inSingle = !inSingle
			hasToken = true
		case (ch == ' ' || ch == '\t') && !inSingle && !inDouble:
			if hasToken {
				tokens = append(tokens, cur.String())
				cur.Reset()
				hasToken = false
			}
		default:
			cur.WriteByte(ch)
			hasToken = true
		}
	}
	if hasToken {
		tokens = append(tokens, cur.String())
	}
	if len(tokens) == 0 {
		return "", nil
	}
	return tokens[0], tokens[1:]
}

// InferWorkingDir falls back to a reasonable working directory when OS CWD lookup is unavailable.
func InferWorkingDir(proc ProcessInfo) string {
	if strings.TrimSpace(proc.WorkingDir) != "" {
		return strings.TrimSpace(proc.WorkingDir)
	}
	_, args := SplitCommandLine(proc.CommandLine)
	for _, a := range args {
		if strings.HasPrefix(a, "-") {
			continue
		}
		if strings.ContainsAny(a, `/\`) {
			dir := filepath.Dir(strings.ReplaceAll(a, `\`, `/`))
			base := strings.ToLower(filepath.Base(dir))
			if base == "scripts" || base == "bin" || base == "src" {
				parent := filepath.Dir(dir)
				if parent != "." && parent != "/" {
					dir = parent
				}
			}
			if strings.Contains(a, `\`) {
				return strings.ReplaceAll(dir, `/`, `\`)
			}
			return dir
		}
	}
	return ""
}

// BuildRelaunchSpec reconstructs executable, args, cwd, and detached preview for a stopped app.
func BuildRelaunchSpec(proc ProcessInfo, targetOS string) RelaunchSpec {
	clean := sanitizeProcess(proc)
	exe, args := SplitCommandLine(proc.CommandLine)
	cwd := InferWorkingDir(proc)

	var preview string
	if strings.EqualFold(targetOS, "windows") {
		preview = fmt.Sprintf(
			"Win32_Process Create (no handle inheritance, cwd=%q): %s",
			cwd,
			clean.RedactedCommandLine,
		)
	} else {
		preview = fmt.Sprintf(
			"setsid (stdio=/dev/null, cwd=%q): %s",
			cwd,
			clean.RedactedCommandLine,
		)
	}

	return RelaunchSpec{
		Process:         clean,
		Executable:      exe,
		Args:            args,
		WorkingDir:      cwd,
		DetachedPreview: preview,
	}
}

// Evaluate inspects a NodeSnapshot and produces a deterministic RepairPlan without side effects.
func Evaluate(snap NodeSnapshot, selfPID int) RepairPlan {
	plan := RepairPlan{
		LogPath:        snap.LogPath,
		RunningVersion: snap.RunningVersion,
		RestartAction:  RestartNone,
	}
	if snap.Update.Committed != nil {
		plan.CommittedVersion = snap.Update.Committed.Version
	}

	targetVersion := snap.StagedVersion
	if snap.Update.Trial != nil && snap.Update.Trial.Version != "" {
		targetVersion = snap.Update.Trial.Version
	}
	if targetVersion == "" {
		targetVersion = plan.CommittedVersion
	}
	if targetVersion == "" {
		targetVersion = snap.RunningVersion
	}
	plan.TargetVersion = targetVersion

	trialStartsZero := snap.Update.Trial != nil && snap.Update.Trial.Starts == 0
	baselineVersion := snap.RunningVersion
	if baselineVersion == "" {
		baselineVersion = plan.CommittedVersion
	}
	stagedNewer := snap.StagedVersion != "" && baselineVersion != "" && VersionNewer(snap.StagedVersion, baselineVersion)

	runningDialtoneSet := make(map[int]bool, len(snap.RunningDialtonePIDs))
	for _, pid := range snap.RunningDialtonePIDs {
		runningDialtoneSet[pid] = true
	}
	supervisorSet := make(map[int]bool, len(snap.SupervisorPIDs))
	for _, pid := range snap.SupervisorPIDs {
		supervisorSet[pid] = true
	}

	var sanitizedHolders []ProcessInfo
	for _, h := range snap.LogHolders {
		sanitizedHolders = append(sanitizedHolders, sanitizeProcess(h))
	}
	plan.Holders = sanitizedHolders

	// Detection rules (step 1a):
	// 1. update.json has trial version with starts == 0 AND no running dialtone node process
	//    (or staged trial version never started even though an older binary is still running).
	// 2. staged binary version is newer than running/committed AND no running dialtone node process
	//    (or running binary is behind staged version).
	// 3. no running dialtone node process AND supervisor log cannot be opened for append.
	if trialStartsZero && !snap.NodeRunning {
		plan.Reasons = append(plan.Reasons, fmt.Sprintf("update.json has trial %s with starts=0 and no running dialtone node process", snap.Update.Trial.Version))
	} else if trialStartsZero && snap.NodeRunning && snap.RunningVersion != "" && VersionNewer(snap.Update.Trial.Version, snap.RunningVersion) {
		plan.Reasons = append(plan.Reasons, fmt.Sprintf("update.json has trial %s with starts=0 while running version is %s", snap.Update.Trial.Version, snap.RunningVersion))
	}

	if stagedNewer && !snap.NodeRunning {
		plan.Reasons = append(plan.Reasons, fmt.Sprintf("staged binary %s is newer than committed %s and no running dialtone node process", snap.StagedVersion, baselineVersion))
	} else if stagedNewer && snap.NodeRunning {
		plan.Reasons = append(plan.Reasons, fmt.Sprintf("staged binary %s is newer than running version %s", snap.StagedVersion, snap.RunningVersion))
	}

	if !snap.NodeRunning && !snap.LogOpenableForAppend {
		plan.Reasons = append(plan.Reasons, fmt.Sprintf("no running dialtone node process and supervisor log %q cannot be opened for append", snap.LogPath))
	}

	if len(plan.Reasons) == 0 {
		plan.Healthy = true
		plan.Stuck = false
		return plan
	}

	plan.Stuck = true
	plan.Healthy = false

	// Classify each log holder into ToStop vs NeverStopSkipped, and for stoppable holders
	// decide Relaunch vs OneShotSkipped.
	seenPID := map[int]bool{}
	for _, h := range sanitizedHolders {
		if h.PID <= 0 || seenPID[h.PID] {
			continue
		}
		seenPID[h.PID] = true

		if runningDialtoneSet[h.PID] {
			plan.NeverStopSkipped = append(plan.NeverStopSkipped, SkippedProcess{
				Process: h,
				Reason:  "running dialtone node process",
			})
			continue
		}
		if protected, reason := IsNeverStop(h, supervisorSet, selfPID); protected {
			plan.NeverStopSkipped = append(plan.NeverStopSkipped, SkippedProcess{
				Process: h,
				Reason:  reason,
			})
			continue
		}

		plan.ToStop = append(plan.ToStop, h)
		relaunch, reason := ClassifyRelaunch(h)
		if relaunch {
			plan.ToRelaunch = append(plan.ToRelaunch, BuildRelaunchSpec(h, snap.TargetOS))
		} else {
			plan.OneShotSkipped = append(plan.OneShotSkipped, SkippedProcess{
				Process: h,
				Reason:  reason,
			})
		}
	}

	if snap.SupervisorRunning {
		plan.RestartAction = RestartWaitSupervisor
	} else {
		plan.RestartAction = RestartStartService
	}

	return plan
}

// FormatPlan renders a human-readable summary of a RepairPlan (safe for logs, secrets redacted).
func FormatPlan(rep RepairReport) string {
	var b strings.Builder
	version := rep.Version
	if version == "" {
		version = rep.StagedVersion
	}
	if rep.Plan.Healthy {
		fmt.Fprintf(&b, "node=%s status=healthy, version %s\n", rep.Node, version)
		if rep.PeerDetail != "" {
			fmt.Fprintf(&b, "  peers: %s\n", rep.PeerDetail)
		}
		return b.String()
	}

	mode := "repair"
	if rep.DryRun {
		mode = "dry-run"
	}
	fmt.Fprintf(&b, "node=%s status=%s mode=%s target_version=%s\n", rep.Node, rep.Status, mode, rep.Plan.TargetVersion)
	if rep.Plan.LogPath != "" {
		fmt.Fprintf(&b, "  log: %s (openable_for_append=%v)\n", rep.Plan.LogPath, rep.Snapshot.LogOpenableForAppend)
	}
	for _, r := range rep.Plan.Reasons {
		fmt.Fprintf(&b, "  reason: %s\n", r)
	}
	if len(rep.Plan.Holders) > 0 {
		fmt.Fprintf(&b, "  log_holders (%d):\n", len(rep.Plan.Holders))
		for _, h := range rep.Plan.Holders {
			fmt.Fprintf(&b, "    pid=%d name=%s start=%s cmd=%s\n", h.PID, h.Name, nonEmpty(h.StartTime, "unknown"), h.RedactedCommandLine)
		}
	} else {
		fmt.Fprintf(&b, "  log_holders: none detected\n")
	}
	if len(rep.Plan.ToStop) > 0 {
		fmt.Fprintf(&b, "  plan_stop (%d):\n", len(rep.Plan.ToStop))
		for _, p := range rep.Plan.ToStop {
			fmt.Fprintf(&b, "    stop pid=%d name=%s cwd=%s cmd=%s\n", p.PID, p.Name, nonEmpty(p.WorkingDir, "-"), p.RedactedCommandLine)
		}
	}
	if len(rep.Plan.NeverStopSkipped) > 0 {
		fmt.Fprintf(&b, "  never_stop_skipped (%d):\n", len(rep.Plan.NeverStopSkipped))
		for _, sk := range rep.Plan.NeverStopSkipped {
			fmt.Fprintf(&b, "    keep pid=%d name=%s (%s)\n", sk.Process.PID, sk.Process.Name, sk.Reason)
		}
	}
	fmt.Fprintf(&b, "  restart: %s (supervisor=%s running=%v)\n", rep.Plan.RestartAction, nonEmpty(rep.Snapshot.SupervisorKind, "none"), rep.Snapshot.SupervisorRunning)
	if len(rep.Plan.ToRelaunch) > 0 {
		fmt.Fprintf(&b, "  plan_relaunch (%d):\n", len(rep.Plan.ToRelaunch))
		for _, r := range rep.Plan.ToRelaunch {
			fmt.Fprintf(&b, "    relaunch %s\n", r.DetachedPreview)
		}
	}
	if len(rep.Plan.OneShotSkipped) > 0 {
		fmt.Fprintf(&b, "  one_shot_skipped (%d):\n", len(rep.Plan.OneShotSkipped))
		for _, sk := range rep.Plan.OneShotSkipped {
			fmt.Fprintf(&b, "    skip pid=%d name=%s (%s)\n", sk.Process.PID, sk.Process.Name, sk.Reason)
		}
	}
	for _, a := range rep.ActionsTaken {
		fmt.Fprintf(&b, "  action: %s\n", a)
	}
	if rep.Error != "" {
		fmt.Fprintf(&b, "  error: %s\n", rep.Error)
	}
	return b.String()
}

func nonEmpty(v, fallback string) string {
	if strings.TrimSpace(v) == "" {
		return fallback
	}
	return v
}
