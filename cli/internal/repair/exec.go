package repair

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
	"time"

	rt "github.com/timcash/dialtone/cli/internal/runtime"
)

const psPebReaderTypeDef = `
if (-not ([System.Management.Automation.PSTypeName]'PebReader').Type) {
  Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
using System.Text;
public class PebReader {
  [StructLayout(LayoutKind.Sequential)]
  struct PROCESS_BASIC_INFORMATION {
    public IntPtr Reserved1;
    public IntPtr PebBaseAddress;
    public IntPtr Reserved2_0;
    public IntPtr Reserved2_1;
    public IntPtr UniqueProcessId;
    public IntPtr Reserved3;
  }
  [StructLayout(LayoutKind.Sequential)]
  struct UNICODE_STRING {
    public ushort Length;
    public ushort MaximumLength;
    public IntPtr Buffer;
  }
  [DllImport("kernel32.dll", SetLastError=true)] static extern IntPtr OpenProcess(uint access, bool inherit, int pid);
  [DllImport("kernel32.dll", SetLastError=true)] static extern bool CloseHandle(IntPtr h);
  [DllImport("kernel32.dll", SetLastError=true)] static extern bool ReadProcessMemory(IntPtr h, IntPtr addr, byte[] buf, int size, out IntPtr read);
  [DllImport("ntdll.dll")] static extern int NtQueryInformationProcess(IntPtr h, int cls, ref PROCESS_BASIC_INFORMATION pbi, int len, out int retLen);
  public static string GetCwd(int pid) {
    if (IntPtr.Size != 8) return "";
    IntPtr h = OpenProcess(0x0410, false, pid);
    if (h == IntPtr.Zero) return "";
    try {
      PROCESS_BASIC_INFORMATION pbi = new PROCESS_BASIC_INFORMATION();
      int retLen = 0;
      if (NtQueryInformationProcess(h, 0, ref pbi, Marshal.SizeOf(pbi), out retLen) != 0) return "";
      byte[] ptrBuf = new byte[8];
      IntPtr n;
      if (!ReadProcessMemory(h, IntPtr.Add(pbi.PebBaseAddress, 0x20), ptrBuf, 8, out n)) return "";
      IntPtr procParams = new IntPtr(BitConverter.ToInt64(ptrBuf, 0));
      byte[] usBuf = new byte[16];
      if (!ReadProcessMemory(h, IntPtr.Add(procParams, 0x38), usBuf, 16, out n)) return "";
      ushort len = BitConverter.ToUInt16(usBuf, 0);
      IntPtr strPtr = new IntPtr(BitConverter.ToInt64(usBuf, 8));
      if (len == 0 || len > 4096 || strPtr == IntPtr.Zero) return "";
      byte[] strBytes = new byte[len];
      if (!ReadProcessMemory(h, strPtr, strBytes, len, out n)) return "";
      return Encoding.Unicode.GetString(strBytes).TrimEnd('\\');
    } catch {
      return "";
    } finally {
      CloseHandle(h);
    }
  }
}
"@ -ErrorAction SilentlyContinue
}
`

const psRmCheckTypeDef = `
if (-not ([System.Management.Automation.PSTypeName]'DtRmCheck').Type) {
  Add-Type -TypeDefinition @"
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
public class DtRmCheck {
  [StructLayout(LayoutKind.Sequential)]
  struct RM_UNIQUE_PROCESS { public int dwProcessId; public System.Runtime.InteropServices.ComTypes.FILETIME ProcessStartTime; }
  [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
  struct RM_PROCESS_INFO {
    public RM_UNIQUE_PROCESS Process;
    [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 256)] public string strAppName;
    [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 64)] public string strServiceShortName;
    public int ApplicationType;
    public uint AppStatus;
    public uint TSSessionId;
    [MarshalAs(UnmanagedType.Bool)] public bool bRestartable;
  }
  [DllImport("rstrtmgr.dll", CharSet = CharSet.Unicode)] static extern int RmStartSession(out uint h, int flags, string key);
  [DllImport("rstrtmgr.dll")] static extern int RmEndSession(uint h);
  [DllImport("rstrtmgr.dll", CharSet = CharSet.Unicode)] static extern int RmRegisterResources(uint h, uint nFiles, string[] files, uint nApps, IntPtr apps, uint nSvcs, string[] svcs);
  [DllImport("rstrtmgr.dll", CharSet = CharSet.Unicode)] static extern int RmGetList(uint h, out uint needed, ref uint count, [In, Out] RM_PROCESS_INFO[] apps, ref uint reasons);
  public static int[] Holders(string path) {
    uint h; string key = Guid.NewGuid().ToString();
    if (RmStartSession(out h, 0, key) != 0) return new int[0];
    try {
      string[] files = new string[] { path };
      if (RmRegisterResources(h, 1, files, 0, IntPtr.Zero, 0, null) != 0) return new int[0];
      uint needed = 0, count = 0, reason = 0;
      int res = RmGetList(h, out needed, ref count, null, ref reason);
      if (res == 234 && needed > 0) {
        var info = new RM_PROCESS_INFO[needed]; count = needed;
        if (RmGetList(h, out needed, ref count, info, ref reason) == 0) {
          var pids = new List<int>();
          for (int i = 0; i < count; i++) pids.Add(info[i].Process.dwProcessId);
          return pids.ToArray();
        }
      }
      return new int[0];
    } finally { RmEndSession(h); }
  }
}
"@ -ErrorAction SilentlyContinue
}
`

// Executor abstracts local and remote node operations for testability.
type Executor interface {
	Inspect(ctx context.Context, node string) (snap NodeSnapshot, remote bool, err error)
	StopPIDs(ctx context.Context, node, targetOS string, pids []int) error
	StartService(ctx context.Context, node, targetOS, stateDir, supervisorPath string) error
	WaitAndVerify(ctx context.Context, node, targetOS string) (NodeSnapshot, error)
	RelaunchDetached(ctx context.Context, node, targetOS string, spec RelaunchSpec) (int, error)
}

// RunOptions configures `dialtone repair update`.
type RunOptions struct {
	Node   string
	DryRun bool
}

// RunUpdate executes the full detection, plan, optional repair, verification, and detached relaunch flow.
// Exit codes: 0 healthy or repaired, 1 repair failed, 2 stuck but dry-run.
func RunUpdate(ctx context.Context, exec Executor, opts RunOptions) (RepairReport, int) {
	rep := RepairReport{
		Schema: "dialtone.repair.update.v1",
		Node:   opts.Node,
		DryRun: opts.DryRun,
	}

	snap, isRemote, err := exec.Inspect(ctx, opts.Node)
	if err != nil {
		rep.Status = "failed"
		rep.Error = err.Error()
		return rep, 1
	}

	rep.Node = snap.Node
	rep.TargetOS = snap.TargetOS
	rep.Remote = isRemote
	rep.StagedVersion = snap.StagedVersion
	rep.PeersSeen = snap.PeerSeen
	rep.PeerDetail = snap.PeerDetail
	rep.Snapshot = snap

	plan := Evaluate(snap, os.Getpid())
	rep.Plan = plan

	if plan.Healthy {
		rep.Status = "healthy"
		rep.Version = nonEmpty(snap.RunningVersion, nonEmpty(plan.CommittedVersion, snap.StagedVersion))
		rep.Verified = true
		return rep, 0
	}

	if opts.DryRun {
		rep.Status = "stuck_dry_run"
		rep.Version = nonEmpty(snap.RunningVersion, plan.CommittedVersion)
		return rep, 2
	}

	// Defense-in-depth: re-verify never-stop list immediately before terminating any PID.
	supervisorSet := map[int]bool{}
	for _, pid := range snap.SupervisorPIDs {
		supervisorSet[pid] = true
	}
	var pidsToStop []int
	for _, p := range plan.ToStop {
		if protected, reason := IsNeverStop(p, supervisorSet, os.Getpid()); protected {
			rep.ActionsTaken = append(rep.ActionsTaken, fmt.Sprintf("skip pid %d (%s): %s", p.PID, p.Name, reason))
			continue
		}
		pidsToStop = append(pidsToStop, p.PID)
	}

	if len(pidsToStop) > 0 {
		if err := exec.StopPIDs(ctx, snap.Node, snap.TargetOS, pidsToStop); err != nil {
			rep.Status = "failed"
			rep.Error = fmt.Sprintf("stop log holders %v: %v", pidsToStop, err)
			return rep, 1
		}
		rep.ActionsTaken = append(rep.ActionsTaken, fmt.Sprintf("stopped log holder PIDs: %v", pidsToStop))
	}

	if plan.RestartAction == RestartStartService {
		if err := exec.StartService(ctx, snap.Node, snap.TargetOS, snap.StateDir, snap.SupervisorPath); err != nil {
			rep.Status = "failed"
			rep.Error = fmt.Sprintf("start installed service: %v", err)
			return rep, 1
		}
		rep.ActionsTaken = append(rep.ActionsTaken, "started dialtone via installed service")
	} else {
		rep.ActionsTaken = append(rep.ActionsTaken, "waiting for supervisor to relaunch dialtone")
	}

	after, err := exec.WaitAndVerify(ctx, snap.Node, snap.TargetOS)
	if err != nil {
		rep.Status = "failed"
		rep.Error = fmt.Sprintf("verify restarted node: %v", err)
		return rep, 1
	}

	rep.PeersSeen = after.PeerSeen
	rep.PeerDetail = after.PeerDetail
	rep.Version = nonEmpty(after.RunningVersion, after.StagedVersion)
	rep.StagedVersion = nonEmpty(after.StagedVersion, snap.StagedVersion)

	versionMatch := plan.TargetVersion == "" || rep.Version == plan.TargetVersion
	if !after.NodeRunning || !versionMatch || !after.PeerSeen {
		rep.Status = "failed"
		rep.Verified = false
		rep.Error = fmt.Sprintf(
			"post-repair verification failed: running=%v version=%q expected=%q peers_seen=%v (%s)",
			after.NodeRunning, rep.Version, plan.TargetVersion, after.PeerSeen, after.PeerDetail,
		)
		return rep, 1
	}
	rep.Verified = true
	rep.ActionsTaken = append(rep.ActionsTaken, fmt.Sprintf("verified version=%s running=true peers_seen=true (%s)", rep.Version, after.PeerDetail))

	// Step 1e: Relaunch stopped long-running apps detached without handle inheritance;
	// skip one-shot helpers and report why.
	for _, sk := range plan.OneShotSkipped {
		rep.ActionsTaken = append(rep.ActionsTaken, fmt.Sprintf("skipped relaunch of pid=%d (%s): %s", sk.Process.PID, sk.Process.Name, sk.Reason))
	}
	for _, spec := range plan.ToRelaunch {
		newPID, err := exec.RelaunchDetached(ctx, snap.Node, snap.TargetOS, spec)
		if err != nil {
			rep.Status = "failed"
			rep.Error = fmt.Sprintf("relaunch %s (old pid %d): %v", spec.Process.Name, spec.Process.PID, err)
			return rep, 1
		}
		rep.ActionsTaken = append(rep.ActionsTaken, fmt.Sprintf("relaunched %s detached (new_pid=%d cwd=%q): %s", spec.Process.Name, newPID, spec.WorkingDir, spec.Process.RedactedCommandLine))
	}

	rep.Status = "repaired"
	return rep, 0
}

// LiveExecutor executes repair checks locally or over `dialtone exec` for remote nodes.
type LiveExecutor struct {
	RepoRoot   string
	APIBaseURL string
}

// NewLiveExecutor returns a LiveExecutor using the local loopback daemon API and runtime binary.
func NewLiveExecutor(repoRoot string) Executor {
	return &LiveExecutor{
		RepoRoot:   repoRoot,
		APIBaseURL: "http://127.0.0.1:8788",
	}
}

type meshAPIResponse struct {
	SelfNode string `json:"self_node"`
	Nodes    []struct {
		Node          string `json:"node"`
		OS            string `json:"os"`
		Arch          string `json:"arch"`
		Version       string `json:"version"`
		UpdatedAtUnix int64  `json:"updated_at_unix"`
		Heard         int    `json:"heard"`
	} `json:"nodes"`
}

type probeAPIResponse struct {
	Node  string `json:"node"`
	Probe struct {
		Beats []struct {
			Peer    string `json:"peer"`
			AgeSecs int64  `json:"age_secs"`
			OK      bool   `json:"ok"`
		} `json:"beats"`
	} `json:"probe"`
}

func (l *LiveExecutor) findRuntimeBinary() (string, error) {
	if home, err := os.UserHomeDir(); err == nil && home != "" {
		installed := filepath.Join(home, ".dialtone", "bin", "dialtone"+rt.ExeSuffix())
		if info, err := os.Stat(installed); err == nil && !info.IsDir() {
			return installed, nil
		}
	}
	if p, err := rt.LookupTool("dialtone"); err == nil {
		return p, nil
	}
	if l.RepoRoot != "" {
		if existing := rt.FindExistingBinary(l.RepoRoot, "dialtone"); existing != "" {
			return existing, nil
		}
	}
	return "", errors.New("dialtone runtime binary not found in ~/.dialtone/bin, PATH, or dist/")
}

func (l *LiveExecutor) fetchMesh(ctx context.Context) (*meshAPIResponse, error) {
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, strings.TrimRight(l.APIBaseURL, "/")+"/api/mesh", nil)
	if err != nil {
		return nil, err
	}
	client := &http.Client{Timeout: 4 * time.Second}
	resp, err := client.Do(req)
	if err != nil {
		return nil, err
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return nil, fmt.Errorf("HTTP %d", resp.StatusCode)
	}
	var out meshAPIResponse
	if err := json.NewDecoder(io.LimitReader(resp.Body, 4<<20)).Decode(&out); err != nil {
		return nil, err
	}
	return &out, nil
}

func (l *LiveExecutor) fetchProbe(ctx context.Context) (*probeAPIResponse, error) {
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, strings.TrimRight(l.APIBaseURL, "/")+"/api/probe", nil)
	if err != nil {
		return nil, err
	}
	client := &http.Client{Timeout: 4 * time.Second}
	resp, err := client.Do(req)
	if err != nil {
		return nil, err
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return nil, fmt.Errorf("HTTP %d", resp.StatusCode)
	}
	var out probeAPIResponse
	if err := json.NewDecoder(io.LimitReader(resp.Body, 2<<20)).Decode(&out); err != nil {
		return nil, err
	}
	return &out, nil
}

func (l *LiveExecutor) resolveLocalNodeName(ctx context.Context) string {
	if mesh, err := l.fetchMesh(ctx); err == nil && strings.TrimSpace(mesh.SelfNode) != "" {
		return strings.TrimSpace(mesh.SelfNode)
	}
	stateDir := defaultStateDir()
	if b, err := os.ReadFile(filepath.Join(stateDir, "config.json")); err == nil {
		var cfg struct {
			NodeName string `json:"node_name"`
		}
		if json.Unmarshal(b, &cfg) == nil && strings.TrimSpace(cfg.NodeName) != "" {
			return strings.TrimSpace(cfg.NodeName)
		}
	}
	h, _ := os.Hostname()
	return strings.TrimSpace(h)
}

func (l *LiveExecutor) isLocalNode(ctx context.Context, requested string) (bool, string) {
	localName := l.resolveLocalNodeName(ctx)
	req := strings.TrimSpace(requested)
	if req == "" || strings.EqualFold(req, "local") || strings.EqualFold(req, "self") || strings.EqualFold(req, localName) {
		if localName == "" {
			localName = req
		}
		return true, localName
	}
	return false, req
}

func defaultStateDir() string {
	if v := strings.TrimSpace(os.Getenv("DIALTONE_STATE_DIR")); v != "" {
		return v
	}
	if home, err := os.UserHomeDir(); err == nil && home != "" {
		return filepath.Join(home, ".dialtone")
	}
	return ".dialtone"
}

func (l *LiveExecutor) populatePeerVisibility(ctx context.Context, node string, isLocal bool, snap *NodeSnapshot) {
	mesh, err := l.fetchMesh(ctx)
	if err == nil {
		for _, n := range mesh.Nodes {
			if strings.EqualFold(n.Node, node) {
				if snap.RunningVersion == "" && n.Version != "" && snap.NodeRunning {
					snap.RunningVersion = n.Version
				}
				if n.Heard > 0 {
					snap.PeerSeen = true
					snap.PeerCount = n.Heard
					snap.PeerDetail = fmt.Sprintf("heard=%d version=%s", n.Heard, n.Version)
				}
				break
			}
		}
	}
	probe, perr := l.fetchProbe(ctx)
	if perr == nil {
		if isLocal {
			okPeers := 0
			for _, b := range probe.Probe.Beats {
				if b.OK {
					okPeers++
				}
			}
			if okPeers > 0 {
				snap.PeerSeen = true
				if okPeers > snap.PeerCount {
					snap.PeerCount = okPeers
				}
				snap.PeerDetail = fmt.Sprintf("%d live peer(s) exchanging beats", okPeers)
			}
		} else {
			for _, b := range probe.Probe.Beats {
				if strings.EqualFold(b.Peer, node) && b.OK {
					snap.PeerSeen = true
					snap.PeerDetail = fmt.Sprintf("seen by local node (beat age %ds)", b.AgeSecs)
					break
				}
			}
		}
	}
}

type execJSONResponse struct {
	Node     string `json:"node"`
	OS       string `json:"os"`
	Shell    string `json:"shell"`
	ExitCode int    `json:"exit_code"`
	Stdout   string `json:"stdout"`
	Stderr   string `json:"stderr"`
	TimedOut bool   `json:"timed_out"`
}

func (l *LiveExecutor) remoteExec(ctx context.Context, node, shell, command string, timeout string) (execJSONResponse, error) {
	bin, err := l.findRuntimeBinary()
	if err != nil {
		return execJSONResponse{}, err
	}
	args := []string{"exec", "--node", node, "--json"}
	if shell != "" {
		args = append(args, "--shell", shell)
	}
	if timeout != "" {
		args = append(args, "--timeout", timeout)
	}
	args = append(args, "--", command)
	cmd := exec.CommandContext(ctx, bin, args...)
	var outBuf, errBuf bytes.Buffer
	cmd.Stdout = &outBuf
	cmd.Stderr = &errBuf
	runErr := cmd.Run()
	raw := strings.TrimSpace(outBuf.String())
	if raw != "" {
		var resp execJSONResponse
		if json.Unmarshal([]byte(raw), &resp) == nil {
			return resp, nil
		}
	}
	if runErr != nil {
		msg := strings.TrimSpace(errBuf.String())
		if msg == "" {
			msg = raw
		}
		return execJSONResponse{}, fmt.Errorf("dialtone exec --node %s failed: %w (%s)", node, runErr, msg)
	}
	return execJSONResponse{}, fmt.Errorf("dialtone exec --node %s returned unexpected output: %s", node, raw)
}

func (l *LiveExecutor) detectRemoteOS(ctx context.Context, node string) (string, error) {
	if mesh, err := l.fetchMesh(ctx); err == nil {
		for _, n := range mesh.Nodes {
			if strings.EqualFold(n.Node, node) && n.OS != "" {
				return strings.ToLower(n.OS), nil
			}
		}
	}
	resp, err := l.remoteExec(ctx, node, "auto", "hostname", "15s")
	if err != nil {
		return "", err
	}
	if resp.OS != "" {
		return strings.ToLower(resp.OS), nil
	}
	return "linux", nil
}

// Inspect collects local or remote node state without modifying anything.
func (l *LiveExecutor) Inspect(ctx context.Context, requestedNode string) (NodeSnapshot, bool, error) {
	isLocal, nodeName := l.isLocalNode(ctx, requestedNode)
	if isLocal {
		snap, err := l.inspectLocal(ctx, nodeName)
		return snap, false, err
	}
	snap, err := l.inspectRemote(ctx, nodeName)
	return snap, true, err
}

func (l *LiveExecutor) inspectLocal(ctx context.Context, nodeName string) (NodeSnapshot, error) {
	stateDir := defaultStateDir()
	binPath := filepath.Join(stateDir, "bin", "dialtone"+rt.ExeSuffix())
	snap := NodeSnapshot{
		Node:       nodeName,
		TargetOS:   runtime.GOOS,
		StateDir:   stateDir,
		BinaryPath: binPath,
	}

	if b, err := os.ReadFile(filepath.Join(stateDir, "update.json")); err == nil {
		if st, err := ParseUpdateJSON(b); err == nil {
			snap.Update = st
		}
	}
	if _, err := os.Stat(binPath); err == nil {
		if out, err := exec.CommandContext(ctx, binPath, "--version").CombinedOutput(); err == nil {
			snap.StagedVersion = ParseDialtoneVersionOutput(string(out))
		}
	}

	inspectLocalOS(ctx, stateDir, &snap)
	l.populatePeerVisibility(ctx, nodeName, true, &snap)
	if snap.NodeRunning && snap.RunningVersion == "" {
		if snap.Update.Trial != nil && snap.Update.Trial.Starts > 0 {
			snap.RunningVersion = snap.Update.Trial.Version
		} else if snap.Update.Committed != nil {
			snap.RunningVersion = snap.Update.Committed.Version
		} else {
			snap.RunningVersion = snap.StagedVersion
		}
	}
	return snap, nil
}

func (l *LiveExecutor) inspectRemote(ctx context.Context, nodeName string) (NodeSnapshot, error) {
	targetOS, err := l.detectRemoteOS(ctx, nodeName)
	if err != nil {
		return NodeSnapshot{}, fmt.Errorf("reach remote node %q via dialtone exec: %w", nodeName, err)
	}
	if strings.Contains(targetOS, "win") {
		snap, err := l.inspectRemoteWindows(ctx, nodeName)
		if err != nil {
			return NodeSnapshot{}, err
		}
		l.populatePeerVisibility(ctx, nodeName, false, &snap)
		return snap, nil
	}
	snap, err := l.inspectRemoteUnix(ctx, nodeName, targetOS)
	if err != nil {
		return NodeSnapshot{}, err
	}
	l.populatePeerVisibility(ctx, nodeName, false, &snap)
	return snap, nil
}

func (l *LiveExecutor) inspectRemoteWindows(ctx context.Context, nodeName string) (NodeSnapshot, error) {
	psScript := "$ProgressPreference = 'SilentlyContinue'\n" + psPebReaderTypeDef + "\n" + psRmCheckTypeDef + `
$stateDir = if ($env:DIALTONE_STATE_DIR) { [string]$env:DIALTONE_STATE_DIR } else { [string](Join-Path $env:USERPROFILE ".dialtone") }
$binPath = [string](Join-Path $stateDir "bin\dialtone.exe")
$stagedVersion = ""
if (Test-Path $binPath) {
  try { $stagedVersion = [string]((& $binPath --version 2>&1 | Out-String).Trim()) } catch {}
}
$updateRaw = ""
$updateFile = [string](Join-Path $stateDir "update.json")
if (Test-Path $updateFile) {
  try { $updateRaw = [System.IO.File]::ReadAllText($updateFile) } catch {}
}
$cmdPath = [string](Join-Path $stateDir "start-dialtone.cmd")
$supKind = ""
$supPath = ""
$cmdText = ""
if (Test-Path $cmdPath) {
  $supKind = "windows-cmd"
  $supPath = $cmdPath
  try { $cmdText = [System.IO.File]::ReadAllText($cmdPath) } catch {}
}
$logPath = [string](Join-Path $stateDir "daemon.log")
if ($cmdText -match '>>\s*"([^"]+)"') { $logPath = [string]$Matches[1] }
elseif ($cmdText -match '>>\s*([^\s>&]+)') { $logPath = [string]$Matches[1] }

$allProcs = @(Get-CimInstance Win32_Process -Filter "Name='dialtone.exe' OR Name='cmd.exe' OR Name='conhost.exe'" -ErrorAction SilentlyContinue)
$dtPids = @()
$supPids = @()
foreach ($p in $allProcs) {
  $n = ([string]$p.Name).ToLowerInvariant()
  $c = ([string]$p.CommandLine).ToLowerInvariant()
  if ($n -eq "dialtone.exe" -and ($c -like "* up*" -or $c -notlike "* *")) {
    $dtPids += [int]$p.ProcessId
  }
  if ($c -like "*start-dialtone.cmd*") {
    $supPids += [int]$p.ProcessId
  }
}

$openable = $true
if (Test-Path $logPath) {
  try {
    $fs = [System.IO.File]::Open($logPath, [System.IO.FileMode]::Append, [System.IO.FileAccess]::Write, [System.IO.FileShare]::Read)
    $fs.Close()
    $openable = $true
  } catch {
    $openable = $false
  }
}

$holders = @()
if (Test-Path $logPath) {
  $hpids = @([DtRmCheck]::Holders($logPath))
  if ($hpids.Count -gt 0) {
    $filter = ($hpids | ForEach-Object { "ProcessId=$_" }) -join " OR "
    $hprocs = @(Get-CimInstance Win32_Process -Filter $filter -ErrorAction SilentlyContinue)
    foreach ($hp in $hprocs) {
      if ([int]$hp.ProcessId -eq $PID) { continue }
      $st = ""
      if ($hp.CreationDate) { $st = $hp.CreationDate.ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ssZ") }
      $cwd = ""
      try { $cwd = [PebReader]::GetCwd([int]$hp.ProcessId) } catch { $cwd = "" }
      $holders += [PSCustomObject]@{
        pid = [int]$hp.ProcessId
        name = [string]$hp.Name
        start_time = $st
        command_line = [string]$hp.CommandLine
        working_dir = [string]$cwd
      }
    }
  }
}

[PSCustomObject]@{
  state_dir = $stateDir
  binary_path = $binPath
  staged_version = $stagedVersion
  update_raw = $updateRaw
  supervisor_kind = $supKind
  supervisor_path = $supPath
  supervisor_running = ($supPids.Count -gt 0)
  supervisor_pids = $supPids
  node_running = ($dtPids.Count -gt 0)
  running_dialtone_pids = $dtPids
  log_path = $logPath
  log_openable = $openable
  holders = $holders
} | ConvertTo-Json -Compress -Depth 4
`
	b64 := base64.StdEncoding.EncodeToString([]byte(psScript))
	wrapper := fmt.Sprintf(`[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('%s')) | iex`, b64)
	resp, err := l.remoteExec(ctx, nodeName, "powershell", wrapper, "30s")
	if err != nil {
		return NodeSnapshot{}, err
	}
	if resp.ExitCode != 0 {
		return NodeSnapshot{}, fmt.Errorf("remote Windows inspect failed (exit %d): %s", resp.ExitCode, strings.TrimSpace(resp.Stderr))
	}

	var wire struct {
		StateDir            string `json:"state_dir"`
		BinaryPath          string `json:"binary_path"`
		StagedVersion       string `json:"staged_version"`
		UpdateRaw           string `json:"update_raw"`
		SupervisorKind      string `json:"supervisor_kind"`
		SupervisorPath      string `json:"supervisor_path"`
		SupervisorRunning   bool   `json:"supervisor_running"`
		SupervisorPIDs      []int  `json:"supervisor_pids"`
		NodeRunning         bool   `json:"node_running"`
		RunningDialtonePIDs []int  `json:"running_dialtone_pids"`
		LogPath             string `json:"log_path"`
		LogOpenable         bool   `json:"log_openable"`
		Holders             []struct {
			PID         int    `json:"pid"`
			Name        string `json:"name"`
			StartTime   string `json:"start_time"`
			CommandLine string `json:"command_line"`
			WorkingDir  string `json:"working_dir"`
		} `json:"holders"`
	}
	payload := extractJSONObject(resp.Stdout)
	if err := json.Unmarshal([]byte(payload), &wire); err != nil {
		return NodeSnapshot{}, fmt.Errorf("decode remote Windows inspect JSON: %w (stdout=%q)", err, truncateStr(resp.Stdout, 300))
	}

	snap := NodeSnapshot{
		Node:                 nodeName,
		TargetOS:             "windows",
		StateDir:             wire.StateDir,
		BinaryPath:           wire.BinaryPath,
		StagedVersion:        ParseDialtoneVersionOutput(wire.StagedVersion),
		NodeRunning:          wire.NodeRunning,
		RunningDialtonePIDs:  wire.RunningDialtonePIDs,
		SupervisorKind:       wire.SupervisorKind,
		SupervisorPath:       wire.SupervisorPath,
		SupervisorRunning:    wire.SupervisorRunning,
		SupervisorPIDs:       wire.SupervisorPIDs,
		LogPath:              wire.LogPath,
		LogOpenableForAppend: wire.LogOpenable,
	}
	if st, err := ParseUpdateJSON([]byte(wire.UpdateRaw)); err == nil {
		snap.Update = st
	}
	for _, h := range wire.Holders {
		proc := ProcessInfo{
			PID:                 h.PID,
			Name:                h.Name,
			StartTime:           h.StartTime,
			CommandLine:         h.CommandLine,
			RedactedCommandLine: RedactSecrets(h.CommandLine),
			WorkingDir:          h.WorkingDir,
		}
		if proc.WorkingDir == "" {
			proc.WorkingDir = InferWorkingDir(proc)
		}
		snap.LogHolders = append(snap.LogHolders, proc)
	}
	if snap.NodeRunning && snap.RunningVersion == "" {
		if snap.Update.Trial != nil && snap.Update.Trial.Starts > 0 {
			snap.RunningVersion = snap.Update.Trial.Version
		} else if snap.Update.Committed != nil {
			snap.RunningVersion = snap.Update.Committed.Version
		} else {
			snap.RunningVersion = snap.StagedVersion
		}
	}
	return snap, nil
}

func (l *LiveExecutor) inspectRemoteUnix(ctx context.Context, nodeName, targetOS string) (NodeSnapshot, error) {
	shScript := `set -u
STATE_DIR="${DIALTONE_STATE_DIR:-$HOME/.dialtone}"
BIN_PATH="$STATE_DIR/bin/dialtone"
STAGED_VER=""
if [ -x "$BIN_PATH" ]; then
  STAGED_VER=$("$BIN_PATH" --version 2>/dev/null || true)
fi
UPDATE_B64=""
if [ -f "$STATE_DIR/update.json" ]; then
  UPDATE_B64=$(base64 < "$STATE_DIR/update.json" | tr -d '\r\n')
fi
OS_NAME=$(uname -s | tr '[:upper:]' '[:lower:]')
SUP_KIND=""
SUP_PATH=""
SUP_RUNNING="0"
LOG_PATH="$STATE_DIR/daemon.log"
if [ "$OS_NAME" = "darwin" ]; then
  PLIST="$HOME/Library/LaunchAgents/com.timcash.dialtone.plist"
  if [ -f "$PLIST" ]; then
    SUP_KIND="launchd"
    SUP_PATH="$PLIST"
    SUP_RUNNING="1"
    PLIST_B64=$(base64 < "$PLIST" | tr -d '\r\n')
    echo "PLIST_B64=$PLIST_B64"
  fi
else
  UNIT="$HOME/.config/systemd/user/dialtone.service"
  if [ -f "$UNIT" ]; then
    SUP_KIND="systemd-user"
    SUP_PATH="$UNIT"
    if systemctl --user is-enabled dialtone.service >/dev/null 2>&1; then
      SUP_RUNNING="1"
    fi
  fi
fi
DT_PIDS=$(ps -axo pid=,args= 2>/dev/null | awk '$2 ~ /(^|\/)dialtone$/ && $0 ~ / up( |$)/ {printf "%s ", $1}')
OPENABLE="1"
if [ -f "$LOG_PATH" ]; then
  if ( : >> "$LOG_PATH" ) 2>/dev/null; then
    OPENABLE="1"
  else
    OPENABLE="0"
  fi
fi
echo "OS_NAME=$OS_NAME"
echo "STATE_DIR=$STATE_DIR"
echo "BIN_PATH=$BIN_PATH"
echo "STAGED_VER=$STAGED_VER"
echo "UPDATE_B64=$UPDATE_B64"
echo "SUP_KIND=$SUP_KIND"
echo "SUP_PATH=$SUP_PATH"
echo "SUP_RUNNING=$SUP_RUNNING"
echo "LOG_PATH=$LOG_PATH"
echo "OPENABLE=$OPENABLE"
echo "DT_PIDS=$DT_PIDS"

HOLDER_PIDS=""
if [ -f "$LOG_PATH" ]; then
  if command -v lsof >/dev/null 2>&1; then
    HOLDER_PIDS=$(lsof -F p -- "$LOG_PATH" 2>/dev/null | sed -n 's/^p//p' | sort -u)
  elif [ -d /proc ]; then
    for d in /proc/[0-9]*; do
      p=${d#/proc/}
      for fd in "$d"/fd/*; do
        target=$(readlink "$fd" 2>/dev/null || true)
        if [ "$target" = "$LOG_PATH" ]; then
          HOLDER_PIDS="$HOLDER_PIDS $p"
          break
        fi
      done
    done
  fi
fi
for hp in $HOLDER_PIDS; do
  [ -n "$hp" ] || continue
  [ "$hp" = "$$" ] && continue
  hname=$(ps -p "$hp" -o comm= 2>/dev/null | tr -d '\r\n')
  hstart=$(ps -p "$hp" -o lstart= 2>/dev/null | tr -d '\r\n')
  hcmd=$(ps -p "$hp" -o args= 2>/dev/null | tr -d '\r\n')
  hcwd=""
  if [ -L "/proc/$hp/cwd" ]; then
    hcwd=$(readlink "/proc/$hp/cwd" 2>/dev/null || true)
  elif command -v lsof >/dev/null 2>&1; then
    hcwd=$(lsof -a -p "$hp" -d cwd -Fn 2>/dev/null | sed -n 's/^n//p' | head -n 1)
  fi
  n64=$(printf '%s' "$hname" | base64 | tr -d '\r\n')
  s64=$(printf '%s' "$hstart" | base64 | tr -d '\r\n')
  w64=$(printf '%s' "$hcwd" | base64 | tr -d '\r\n')
  c64=$(printf '%s' "$hcmd" | base64 | tr -d '\r\n')
  echo "HOLDER=$hp|$n64|$s64|$w64|$c64"
done
`
	b64 := base64.StdEncoding.EncodeToString([]byte(shScript))
	wrapper := fmt.Sprintf("echo '%s' | base64 -d | bash", b64)
	resp, err := l.remoteExec(ctx, nodeName, "bash", wrapper, "30s")
	if err != nil {
		return NodeSnapshot{}, err
	}
	if resp.ExitCode != 0 {
		return NodeSnapshot{}, fmt.Errorf("remote Unix inspect failed (exit %d): %s", resp.ExitCode, strings.TrimSpace(resp.Stderr))
	}

	snap := NodeSnapshot{
		Node:     nodeName,
		TargetOS: targetOS,
	}
	var plistRaw string
	for _, line := range strings.Split(strings.ReplaceAll(resp.Stdout, "\r\n", "\n"), "\n") {
		line = strings.TrimSpace(line)
		if line == "" {
			continue
		}
		k, v, ok := strings.Cut(line, "=")
		if !ok {
			continue
		}
		switch k {
		case "OS_NAME":
			if v != "" {
				snap.TargetOS = v
			}
		case "STATE_DIR":
			snap.StateDir = v
		case "BIN_PATH":
			snap.BinaryPath = v
		case "STAGED_VER":
			snap.StagedVersion = ParseDialtoneVersionOutput(v)
		case "UPDATE_B64":
			if raw, err := base64.StdEncoding.DecodeString(v); err == nil {
				if st, err := ParseUpdateJSON(raw); err == nil {
					snap.Update = st
				}
			}
		case "PLIST_B64":
			if raw, err := base64.StdEncoding.DecodeString(v); err == nil {
				plistRaw = string(raw)
			}
		case "SUP_KIND":
			snap.SupervisorKind = v
		case "SUP_PATH":
			snap.SupervisorPath = v
		case "SUP_RUNNING":
			snap.SupervisorRunning = (v == "1")
		case "LOG_PATH":
			snap.LogPath = v
		case "OPENABLE":
			snap.LogOpenableForAppend = (v == "1")
		case "DT_PIDS":
			for _, f := range strings.Fields(v) {
				if pid, err := strconv.Atoi(f); err == nil && pid > 0 {
					snap.NodeRunning = true
					snap.RunningDialtonePIDs = append(snap.RunningDialtonePIDs, pid)
				}
			}
		case "HOLDER":
			parts := strings.Split(v, "|")
			if len(parts) == 5 {
				pid, err := strconv.Atoi(parts[0])
				if err != nil || pid <= 0 {
					continue
				}
				nameB, _ := base64.StdEncoding.DecodeString(parts[1])
				startB, _ := base64.StdEncoding.DecodeString(parts[2])
				cwdB, _ := base64.StdEncoding.DecodeString(parts[3])
				cmdB, _ := base64.StdEncoding.DecodeString(parts[4])
				proc := ProcessInfo{
					PID:                 pid,
					Name:                filepath.Base(strings.TrimSpace(string(nameB))),
					StartTime:           strings.TrimSpace(string(startB)),
					WorkingDir:          strings.TrimSpace(string(cwdB)),
					CommandLine:         strings.TrimSpace(string(cmdB)),
					RedactedCommandLine: RedactSecrets(strings.TrimSpace(string(cmdB))),
				}
				if proc.WorkingDir == "" {
					proc.WorkingDir = InferWorkingDir(proc)
				}
				snap.LogHolders = append(snap.LogHolders, proc)
			}
		}
	}
	if plistRaw != "" {
		if parsed := ParseLogPathFromLaunchdPlist(plistRaw); parsed != "" {
			snap.LogPath = parsed
		}
	}
	if snap.NodeRunning && snap.RunningVersion == "" {
		if snap.Update.Trial != nil && snap.Update.Trial.Starts > 0 {
			snap.RunningVersion = snap.Update.Trial.Version
		} else if snap.Update.Committed != nil {
			snap.RunningVersion = snap.Update.Committed.Version
		} else {
			snap.RunningVersion = snap.StagedVersion
		}
	}
	return snap, nil
}

// StopPIDs terminates only the specified PIDs on the target node.
func (l *LiveExecutor) StopPIDs(ctx context.Context, node, targetOS string, pids []int) error {
	isLocal, _ := l.isLocalNode(ctx, node)
	if isLocal {
		var errs []string
		for _, pid := range pids {
			if err := stopPIDLocal(pid); err != nil {
				errs = append(errs, err.Error())
			}
		}
		if len(errs) > 0 {
			return errors.New(strings.Join(errs, "; "))
		}
		return nil
	}

	pidStrs := make([]string, 0, len(pids))
	for _, p := range pids {
		pidStrs = append(pidStrs, strconv.Itoa(p))
	}
	if strings.Contains(strings.ToLower(targetOS), "win") {
		cmd := fmt.Sprintf("foreach ($p in @(%s)) { Stop-Process -Id $p -Force -ErrorAction SilentlyContinue }", strings.Join(pidStrs, ","))
		resp, err := l.remoteExec(ctx, node, "powershell", cmd, "30s")
		if err != nil {
			return err
		}
		if resp.ExitCode != 0 {
			return fmt.Errorf("remote Stop-Process exit %d: %s", resp.ExitCode, strings.TrimSpace(resp.Stderr))
		}
		return nil
	}
	cmd := fmt.Sprintf("for p in %s; do kill -TERM \"$p\" 2>/dev/null || true; done; sleep 2; for p in %s; do kill -0 \"$p\" 2>/dev/null && kill -KILL \"$p\" 2>/dev/null || true; done", strings.Join(pidStrs, " "), strings.Join(pidStrs, " "))
	resp, err := l.remoteExec(ctx, node, "bash", cmd, "30s")
	if err != nil {
		return err
	}
	if resp.ExitCode != 0 {
		return fmt.Errorf("remote kill exit %d: %s", resp.ExitCode, strings.TrimSpace(resp.Stderr))
	}
	return nil
}

// StartService starts the node's installed OS service when no supervisor loop is running.
func (l *LiveExecutor) StartService(ctx context.Context, node, targetOS, stateDir, supervisorPath string) error {
	isLocal, _ := l.isLocalNode(ctx, node)
	if isLocal {
		return startServiceLocal(ctx, stateDir, supervisorPath)
	}
	if strings.Contains(strings.ToLower(targetOS), "win") {
		resp, err := l.remoteExec(ctx, node, "powershell", "schtasks /Run /TN DialtoneDaemon", "20s")
		if err != nil {
			return err
		}
		if resp.ExitCode != 0 {
			return fmt.Errorf("remote schtasks exit %d: %s", resp.ExitCode, strings.TrimSpace(resp.Stderr))
		}
		return nil
	}
	if strings.Contains(strings.ToLower(targetOS), "darwin") || strings.Contains(strings.ToLower(targetOS), "mac") {
		cmd := `uid=$(id -u); launchctl kickstart -k "gui/$uid/com.timcash.dialtone" || launchctl bootstrap "gui/$uid" "$HOME/Library/LaunchAgents/com.timcash.dialtone.plist"`
		resp, err := l.remoteExec(ctx, node, "bash", cmd, "20s")
		if err != nil {
			return err
		}
		if resp.ExitCode != 0 {
			return fmt.Errorf("remote launchctl exit %d: %s", resp.ExitCode, strings.TrimSpace(resp.Stderr))
		}
		return nil
	}
	resp, err := l.remoteExec(ctx, node, "bash", "systemctl --user daemon-reload; systemctl --user restart dialtone.service", "20s")
	if err != nil {
		return err
	}
	if resp.ExitCode != 0 {
		return fmt.Errorf("remote systemctl exit %d: %s", resp.ExitCode, strings.TrimSpace(resp.Stderr))
	}
	return nil
}

// WaitAndVerify polls until dialtone is running, matches the staged version, and is seen by peers.
func (l *LiveExecutor) WaitAndVerify(ctx context.Context, node, _ string) (NodeSnapshot, error) {
	deadline := time.Now().Add(25 * time.Second)
	var lastSnap NodeSnapshot
	var lastErr error
	for time.Now().Before(deadline) {
		snap, _, err := l.Inspect(ctx, node)
		if err == nil {
			lastSnap = snap
			if snap.NodeRunning && snap.PeerSeen {
				return snap, nil
			}
		} else {
			lastErr = err
		}
		select {
		case <-ctx.Done():
			return lastSnap, ctx.Err()
		case <-time.After(2 * time.Second):
		}
	}
	if lastErr != nil && !lastSnap.NodeRunning {
		return lastSnap, lastErr
	}
	return lastSnap, nil
}

// RelaunchDetached starts a stopped long-running app detached without handle inheritance.
func (l *LiveExecutor) RelaunchDetached(ctx context.Context, node, targetOS string, spec RelaunchSpec) (int, error) {
	isLocal, _ := l.isLocalNode(ctx, node)
	if isLocal {
		return relaunchDetachedLocal(ctx, spec)
	}
	if strings.Contains(strings.ToLower(targetOS), "win") {
		cmdB64 := base64.StdEncoding.EncodeToString([]byte(spec.Process.CommandLine))
		cwdB64 := base64.StdEncoding.EncodeToString([]byte(spec.WorkingDir))
		ps := fmt.Sprintf(`
$cmd = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('%s'))
$cwd = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('%s'))
$args = @{ CommandLine = $cmd }
if ($cwd -and (Test-Path $cwd)) { $args.CurrentDirectory = $cwd }
$res = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments $args
if ($res.ReturnValue -ne 0) { throw ("Win32_Process Create returned " + $res.ReturnValue) }
Write-Output $res.ProcessId
`, cmdB64, cwdB64)
		b64 := base64.StdEncoding.EncodeToString([]byte(ps))
		wrapper := fmt.Sprintf(`[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('%s')) | iex`, b64)
		resp, err := l.remoteExec(ctx, node, "powershell", wrapper, "20s")
		if err != nil {
			return 0, err
		}
		if resp.ExitCode != 0 {
			return 0, fmt.Errorf("remote Win32_Process Create failed (exit %d): %s", resp.ExitCode, strings.TrimSpace(resp.Stderr))
		}
		pid, _ := strconv.Atoi(strings.TrimSpace(resp.Stdout))
		return pid, nil
	}

	var quotedArgs []string
	quotedArgs = append(quotedArgs, shellSingleQuote(spec.Executable))
	for _, a := range spec.Args {
		quotedArgs = append(quotedArgs, shellSingleQuote(a))
	}
	cdPart := ""
	if strings.TrimSpace(spec.WorkingDir) != "" {
		cdPart = fmt.Sprintf("cd %s && ", shellSingleQuote(spec.WorkingDir))
	}
	sh := fmt.Sprintf(`%sif command -v setsid >/dev/null 2>&1; then setsid %s </dev/null >/dev/null 2>&1 & echo $!; else nohup %s </dev/null >/dev/null 2>&1 & echo $!; fi`,
		cdPart, strings.Join(quotedArgs, " "), strings.Join(quotedArgs, " "))
	resp, err := l.remoteExec(ctx, node, "bash", sh, "20s")
	if err != nil {
		return 0, err
	}
	if resp.ExitCode != 0 {
		return 0, fmt.Errorf("remote setsid launch failed (exit %d): %s", resp.ExitCode, strings.TrimSpace(resp.Stderr))
	}
	pid, _ := strconv.Atoi(strings.TrimSpace(resp.Stdout))
	return pid, nil
}

func shellSingleQuote(s string) string {
	return "'" + strings.ReplaceAll(s, "'", `'\''`) + "'"
}

func extractJSONObject(raw string) string {
	start := strings.IndexByte(raw, '{')
	end := strings.LastIndexByte(raw, '}')
	if start >= 0 && end > start {
		return raw[start : end+1]
	}
	return strings.TrimSpace(raw)
}

func truncateStr(s string, max int) string {
	if len(s) <= max {
		return s
	}
	return s[:max] + "..."
}
