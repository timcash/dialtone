//go:build windows

package repair

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"syscall"
	"time"
	"unicode/utf16"
	"unsafe"
)

const (
	rmErrorMoreData        = 234
	cchRmMaxAppName        = 255
	cchRmMaxSvcName        = 63
	fileAppendData         = 0x00000004
	createNewProcessGroup  = 0x00000200
	createNoWindow         = 0x08000000
	processTerminate       = 0x0001
	processSynchronize     = 0x00100000
)

type rmUniqueProcess struct {
	ProcessID        uint32
	ProcessStartTime syscall.Filetime
}

type rmProcessInfo struct {
	Process          rmUniqueProcess
	AppName          [cchRmMaxAppName + 1]uint16
	ServiceShortName [cchRmMaxSvcName + 1]uint16
	ApplicationType  uint32
	AppStatus        uint32
	TSSessionID      uint32
	Restartable      int32
}

var (
	modRstrtmgr            = syscall.NewLazyDLL("rstrtmgr.dll")
	procRmStartSession     = modRstrtmgr.NewProc("RmStartSession")
	procRmEndSession       = modRstrtmgr.NewProc("RmEndSession")
	procRmRegisterResource = modRstrtmgr.NewProc("RmRegisterResources")
	procRmGetList          = modRstrtmgr.NewProc("RmGetList")
)

func canOpenLogForAppendLocal(logPath string) bool {
	if strings.TrimSpace(logPath) == "" {
		return true
	}
	if _, err := os.Stat(logPath); os.IsNotExist(err) {
		return true
	}
	p, err := syscall.UTF16PtrFromString(logPath)
	if err != nil {
		return false
	}
	// Match cmd.exe `>> daemon.log`: append access with FILE_SHARE_READ only.
	h, err := syscall.CreateFile(
		p,
		fileAppendData,
		syscall.FILE_SHARE_READ,
		nil,
		syscall.OPEN_ALWAYS,
		syscall.FILE_ATTRIBUTE_NORMAL,
		0,
	)
	if err != nil {
		return false
	}
	_ = syscall.CloseHandle(h)
	return true
}

func rmListHolders(logPath string) ([]ProcessInfo, error) {
	if strings.TrimSpace(logPath) == "" {
		return nil, nil
	}
	if _, err := os.Stat(logPath); err != nil {
		return nil, nil
	}
	var sessionHandle uint32
	sessionKey := make([]uint16, 64)
	r1, _, _ := procRmStartSession.Call(
		uintptr(unsafe.Pointer(&sessionHandle)),
		0,
		uintptr(unsafe.Pointer(&sessionKey[0])),
	)
	if r1 != 0 {
		return nil, fmt.Errorf("RmStartSession failed with code %d", r1)
	}
	defer procRmEndSession.Call(uintptr(sessionHandle))

	fileUTF16, err := syscall.UTF16PtrFromString(logPath)
	if err != nil {
		return nil, err
	}
	files := []*uint16{fileUTF16}
	r1, _, _ = procRmRegisterResource.Call(
		uintptr(sessionHandle),
		1,
		uintptr(unsafe.Pointer(&files[0])),
		0,
		0,
		0,
		0,
	)
	if r1 != 0 {
		return nil, fmt.Errorf("RmRegisterResources failed with code %d", r1)
	}

	var needed, count, reason uint32
	r1, _, _ = procRmGetList.Call(
		uintptr(sessionHandle),
		uintptr(unsafe.Pointer(&needed)),
		uintptr(unsafe.Pointer(&count)),
		0,
		uintptr(unsafe.Pointer(&reason)),
	)
	if r1 == 0 || needed == 0 {
		return nil, nil
	}
	if r1 != rmErrorMoreData {
		return nil, fmt.Errorf("RmGetList size probe failed with code %d", r1)
	}

	buf := make([]rmProcessInfo, needed)
	count = needed
	r1, _, _ = procRmGetList.Call(
		uintptr(sessionHandle),
		uintptr(unsafe.Pointer(&needed)),
		uintptr(unsafe.Pointer(&count)),
		uintptr(unsafe.Pointer(&buf[0])),
		uintptr(unsafe.Pointer(&reason)),
	)
	if r1 != 0 {
		return nil, fmt.Errorf("RmGetList failed with code %d", r1)
	}

	var out []ProcessInfo
	for i := uint32(0); i < count; i++ {
		item := buf[i]
		startStr := ""
		if item.Process.ProcessStartTime.HighDateTime != 0 || item.Process.ProcessStartTime.LowDateTime != 0 {
			nsec := item.Process.ProcessStartTime.Nanoseconds()
			startStr = time.Unix(0, nsec).UTC().Format(time.RFC3339)
		}
		out = append(out, ProcessInfo{
			PID:       int(item.Process.ProcessID),
			Name:      syscall.UTF16ToString(item.AppName[:]),
			StartTime: startStr,
		})
	}
	return out, nil
}

type winProcMeta struct {
	PID         int    `json:"pid"`
	Name        string `json:"name"`
	CommandLine string `json:"command_line"`
	StartTime   string `json:"start_time"`
	WorkingDir  string `json:"working_dir"`
}

func runEncodedPowerShell(ctx context.Context, script string) (string, error) {
	full := "$ProgressPreference = 'SilentlyContinue'\n" + script
	u16 := utf16.Encode([]rune(full))
	raw := make([]byte, len(u16)*2)
	for i, v := range u16 {
		raw[2*i] = byte(v)
		raw[2*i+1] = byte(v >> 8)
	}
	enc := base64.StdEncoding.EncodeToString(raw)
	cmd := exec.CommandContext(ctx, "powershell.exe", "-NoProfile", "-NonInteractive", "-EncodedCommand", enc)
	out, err := cmd.Output()
	return string(out), err
}

func extractJSONArrayOrObject(raw string) string {
	trimmed := strings.TrimSpace(raw)
	idxArr := strings.IndexByte(trimmed, '[')
	idxObj := strings.IndexByte(trimmed, '{')
	switch {
	case idxArr >= 0 && (idxObj < 0 || idxArr < idxObj):
		if end := strings.LastIndexByte(trimmed, ']'); end > idxArr {
			return trimmed[idxArr : end+1]
		}
	case idxObj >= 0:
		if end := strings.LastIndexByte(trimmed, '}'); end > idxObj {
			return trimmed[idxObj : end+1]
		}
	}
	return trimmed
}

func queryWinProcesses(ctx context.Context, pids []int) map[int]winProcMeta {
	result := map[int]winProcMeta{}
	filter := ""
	if len(pids) > 0 {
		parts := make([]string, 0, len(pids))
		for _, p := range pids {
			parts = append(parts, fmt.Sprintf("ProcessId=%d", p))
		}
		filter = "-Filter \"" + strings.Join(parts, " OR ") + "\""
	}
	script := fmt.Sprintf(`
%s
$procs = @(Get-CimInstance Win32_Process %s -ErrorAction SilentlyContinue)
$out = @()
foreach ($p in $procs) {
  $st = ""
  if ($p.CreationDate) { $st = $p.CreationDate.ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ssZ") }
  $cwd = ""
  try { $cwd = [PebReader]::GetCwd([int]$p.ProcessId) } catch { $cwd = "" }
  $out += [PSCustomObject]@{
    pid = [int]$p.ProcessId
    name = [string]$p.Name
    command_line = [string]$p.CommandLine
    start_time = $st
    working_dir = [string]$cwd
  }
}
$out | ConvertTo-Json -Compress -Depth 3
`, psPebReaderTypeDef, filter)

	raw, err := runEncodedPowerShell(ctx, script)
	if err != nil {
		return result
	}
	trimmed := extractJSONArrayOrObject(raw)
	if trimmed == "" || trimmed == "null" {
		return result
	}
	if strings.HasPrefix(trimmed, "{") {
		var single winProcMeta
		if json.Unmarshal([]byte(trimmed), &single) == nil && single.PID > 0 {
			result[single.PID] = single
		}
		return result
	}
	var list []winProcMeta
	if json.Unmarshal([]byte(trimmed), &list) == nil {
		for _, item := range list {
			if item.PID > 0 {
				result[item.PID] = item
			}
		}
	}
	return result
}

func findLogHoldersLocal(ctx context.Context, logPath string) ([]ProcessInfo, error) {
	holders, err := rmListHolders(logPath)
	if err != nil || len(holders) == 0 {
		return holders, err
	}
	pids := make([]int, 0, len(holders))
	for _, h := range holders {
		pids = append(pids, h.PID)
	}
	meta := queryWinProcesses(ctx, pids)
	for i := range holders {
		if m, ok := meta[holders[i].PID]; ok {
			if m.Name != "" {
				holders[i].Name = m.Name
			}
			if m.StartTime != "" {
				holders[i].StartTime = m.StartTime
			}
			holders[i].CommandLine = m.CommandLine
			holders[i].RedactedCommandLine = RedactSecrets(m.CommandLine)
			holders[i].WorkingDir = m.WorkingDir
			if holders[i].WorkingDir == "" {
				holders[i].WorkingDir = InferWorkingDir(holders[i])
			}
		}
	}
	return holders, nil
}

func inspectLocalOS(ctx context.Context, stateDir string, snap *NodeSnapshot) {
	snap.TargetOS = "windows"
	cmdPath := filepath.Join(stateDir, "start-dialtone.cmd")
	if b, err := os.ReadFile(cmdPath); err == nil {
		snap.SupervisorKind = "windows-cmd"
		snap.SupervisorPath = cmdPath
		if parsed := ParseLogPathFromStartCmd(string(b)); parsed != "" {
			snap.LogPath = parsed
		}
	}
	if snap.LogPath == "" {
		snap.LogPath = filepath.Join(stateDir, "daemon.log")
	}

	// Find running dialtone node processes and supervisor cmd.exe loops.
	script := `
$procs = @(Get-CimInstance Win32_Process -Filter "Name='dialtone.exe' OR Name='cmd.exe' OR Name='conhost.exe'" -ErrorAction SilentlyContinue)
$out = @()
foreach ($p in $procs) {
  $out += [PSCustomObject]@{
    pid = [int]$p.ProcessId
    name = [string]$p.Name
    command_line = [string]$p.CommandLine
  }
}
$out | ConvertTo-Json -Compress -Depth 3
`
	raw, err := runEncodedPowerShell(ctx, script)
	if err == nil {
		trimmed := extractJSONArrayOrObject(raw)
		var list []winProcMeta
		if strings.HasPrefix(trimmed, "{") {
			var single winProcMeta
			if json.Unmarshal([]byte(trimmed), &single) == nil {
				list = append(list, single)
			}
		} else if strings.HasPrefix(trimmed, "[") {
			_ = json.Unmarshal([]byte(trimmed), &list)
		}
		for _, p := range list {
			nameLow := strings.ToLower(p.Name)
			cmdLow := strings.ToLower(p.CommandLine)
			if nameLow == "dialtone.exe" && (strings.Contains(cmdLow, " up") || !strings.Contains(cmdLow, " ")) {
				snap.NodeRunning = true
				snap.RunningDialtonePIDs = append(snap.RunningDialtonePIDs, p.PID)
			}
			if strings.Contains(cmdLow, "start-dialtone.cmd") {
				snap.SupervisorRunning = true
				snap.SupervisorPIDs = append(snap.SupervisorPIDs, p.PID)
			}
		}
	}

	snap.LogOpenableForAppend = canOpenLogForAppendLocal(snap.LogPath)
	if holders, err := findLogHoldersLocal(ctx, snap.LogPath); err == nil {
		snap.LogHolders = holders
	}
}

func stopPIDLocal(pid int) error {
	h, err := syscall.OpenProcess(processTerminate|processSynchronize, false, uint32(pid))
	if err != nil {
		return fmt.Errorf("open pid %d: %w", pid, err)
	}
	defer syscall.CloseHandle(h)
	if err := syscall.TerminateProcess(h, 1); err != nil {
		return fmt.Errorf("terminate pid %d: %w", pid, err)
	}
	_, _ = syscall.WaitForSingleObject(h, 3000)
	return nil
}

func startServiceLocal(ctx context.Context, _ string, _ string) error {
	cmd := exec.CommandContext(ctx, "schtasks", "/Run", "/TN", "DialtoneDaemon")
	out, err := cmd.CombinedOutput()
	if err != nil {
		return fmt.Errorf("schtasks /Run /TN DialtoneDaemon failed: %w (%s)", err, strings.TrimSpace(string(out)))
	}
	return nil
}

func relaunchDetachedLocal(_ context.Context, spec RelaunchSpec) (int, error) {
	cmdLine := strings.TrimSpace(spec.Process.CommandLine)
	if cmdLine == "" {
		return 0, fmt.Errorf("cannot relaunch pid %d: empty command line", spec.Process.PID)
	}
	cmdPtr, err := syscall.UTF16PtrFromString(cmdLine)
	if err != nil {
		return 0, err
	}
	var dirPtr *uint16
	if strings.TrimSpace(spec.WorkingDir) != "" {
		dirPtr, err = syscall.UTF16PtrFromString(spec.WorkingDir)
		if err != nil {
			return 0, err
		}
	}
	var si syscall.StartupInfo
	si.Cb = uint32(unsafe.Sizeof(si))
	var pi syscall.ProcessInformation
	// inheritHandles = false guarantees the relaunched app inherits zero handles from this process.
	err = syscall.CreateProcess(
		nil,
		cmdPtr,
		nil,
		nil,
		false,
		createNewProcessGroup|createNoWindow,
		nil,
		dirPtr,
		&si,
		&pi,
	)
	if err != nil {
		return 0, fmt.Errorf("CreateProcess detached for %s: %w", spec.Process.Name, err)
	}
	pid := int(pi.ProcessId)
	_ = syscall.CloseHandle(pi.Thread)
	_ = syscall.CloseHandle(pi.Process)
	return pid, nil
}

func pidLabel(pid int) string {
	return strconv.Itoa(pid)
}
