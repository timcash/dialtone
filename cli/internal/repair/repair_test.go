package repair

import (
	"strings"
	"testing"
)

func TestDetectStuckUpdateWindowsIncident(t *testing.T) {
	rawUpdate := []byte(`{
		"trial": {
			"version": "0.6.1",
			"sha256": "aaaa",
			"starts": 0,
			"had_neighbors": true,
			"beat_interval_secs": 5,
			"installed_unix": 1796010000
		},
		"committed": {
			"version": "0.5.6",
			"sha256": "bbbb"
		},
		"bad": []
	}`)
	st, err := ParseUpdateJSON(rawUpdate)
	if err != nil {
		t.Fatalf("ParseUpdateJSON: %v", err)
	}
	if st.Trial == nil || st.Trial.Version != "0.6.1" || st.Trial.Starts != 0 {
		t.Fatalf("unexpected parsed trial: %+v", st.Trial)
	}

	snap := NodeSnapshot{
		Node:                 "node-win",
		TargetOS:             "windows",
		StateDir:             `C:\Users\demo\.dialtone`,
		BinaryPath:           `C:\Users\demo\.dialtone\bin\dialtone.exe`,
		StagedVersion:        "0.6.1",
		RunningVersion:       "",
		NodeRunning:          false,
		Update:               st,
		SupervisorKind:       "windows-cmd",
		SupervisorPath:       `C:\Users\demo\.dialtone\start-dialtone.cmd`,
		SupervisorRunning:    true,
		SupervisorPIDs:       []int{1000},
		LogPath:              `C:\Users\demo\.dialtone\daemon.log`,
		LogOpenableForAppend: false,
		LogHolders: []ProcessInfo{
			{
				PID:         4001,
				Name:        "powershell.exe",
				StartTime:   "2026-11-27T10:00:00Z",
				CommandLine: `powershell.exe -NoProfile -Command "$l = New-Object System.Net.HttpListener; $l.Prefixes.Add('http://127.0.0.1:18799/'); $l.Start()"`,
				WorkingDir:  `C:\Users\demo`,
			},
			{
				PID:         4002,
				Name:        "node.exe",
				StartTime:   "2026-11-28T09:15:00Z",
				CommandLine: `"C:\Program Files\nodejs\node.exe" C:\Users\demo\jobs\kiosk\repo\scripts\serve_static.mjs 5180`,
				WorkingDir:  `C:\Users\demo\jobs\kiosk\repo`,
			},
		},
	}

	plan := Evaluate(snap, 9999)
	if !plan.Stuck || plan.Healthy {
		t.Fatalf("expected stuck plan, got: %+v", plan)
	}
	if plan.TargetVersion != "0.6.1" {
		t.Fatalf("expected target version 0.6.1, got %q", plan.TargetVersion)
	}
	if len(plan.ToStop) != 2 {
		t.Fatalf("expected 2 PIDs to stop, got %+v", plan.ToStop)
	}
	if len(plan.ToRelaunch) != 1 || plan.ToRelaunch[0].Process.PID != 4002 {
		t.Fatalf("expected only node.exe (4002) to relaunch, got %+v", plan.ToRelaunch)
	}
	if plan.ToRelaunch[0].WorkingDir != `C:\Users\demo\jobs\kiosk\repo` {
		t.Fatalf("unexpected relaunch cwd: %q", plan.ToRelaunch[0].WorkingDir)
	}
	if len(plan.OneShotSkipped) != 1 || plan.OneShotSkipped[0].Process.PID != 4001 {
		t.Fatalf("expected HttpListener powershell (4001) skipped as one-shot, got %+v", plan.OneShotSkipped)
	}
	if plan.RestartAction != RestartWaitSupervisor {
		t.Fatalf("expected RestartWaitSupervisor, got %q", plan.RestartAction)
	}
}

func TestDetectHealthyWindowsAndUnixNodes(t *testing.T) {
	winHealthy := NodeSnapshot{
		Node:                 "node-win",
		TargetOS:             "windows",
		StagedVersion:        "0.6.1",
		RunningVersion:       "0.6.1",
		NodeRunning:          true,
		RunningDialtonePIDs:  []int{28120},
		Update:               UpdateState{Committed: &InstalledVersion{Version: "0.6.1"}},
		SupervisorKind:       "windows-cmd",
		SupervisorRunning:    true,
		SupervisorPIDs:       []int{18868},
		LogPath:              `C:\Users\demo\.dialtone\daemon.log`,
		LogOpenableForAppend: false, // Normal on Windows while dialtone.exe holds daemon.log
		LogHolders: []ProcessInfo{
			{PID: 18868, Name: "cmd.exe", CommandLine: `cmd.exe /c "C:\Users\demo\.dialtone\start-dialtone.cmd"`},
			{PID: 28120, Name: "dialtone.exe", CommandLine: `"C:\Users\demo\.dialtone\bin\dialtone.exe" up --node node-win`},
		},
	}
	planWin := Evaluate(winHealthy, 9999)
	if planWin.Stuck || !planWin.Healthy {
		t.Fatalf("healthy Windows node falsely marked stuck: %+v", planWin)
	}

	unixHealthy := NodeSnapshot{
		Node:                 "node-mac",
		TargetOS:             "darwin",
		StagedVersion:        "0.6.1",
		RunningVersion:       "0.6.1",
		NodeRunning:          true,
		RunningDialtonePIDs:  []int{512},
		Update:               UpdateState{Committed: &InstalledVersion{Version: "0.6.1"}},
		SupervisorKind:       "launchd",
		SupervisorRunning:    true,
		LogPath:              "/Users/demo/.dialtone/daemon.log",
		LogOpenableForAppend: true,
	}
	planUnix := Evaluate(unixHealthy, 9999)
	if planUnix.Stuck || !planUnix.Healthy {
		t.Fatalf("healthy Unix node falsely marked stuck: %+v", planUnix)
	}
}

func TestDetectStuckViaStagedNewerOrLogLockedOnUnix(t *testing.T) {
	stagedNewer := NodeSnapshot{
		Node:                 "node-linux",
		TargetOS:             "linux",
		StagedVersion:        "0.6.2",
		RunningVersion:       "",
		NodeRunning:          false,
		Update:               UpdateState{Committed: &InstalledVersion{Version: "0.6.1"}},
		SupervisorKind:       "systemd-user",
		SupervisorRunning:    false,
		LogPath:              "/home/demo/.dialtone/daemon.log",
		LogOpenableForAppend: true,
	}
	plan1 := Evaluate(stagedNewer, 9999)
	if !plan1.Stuck || plan1.RestartAction != RestartStartService {
		t.Fatalf("expected stuck + start service, got %+v", plan1)
	}

	logBlockedUnix := NodeSnapshot{
		Node:                 "node-linux",
		TargetOS:             "linux",
		StagedVersion:        "0.6.1",
		NodeRunning:          false,
		Update:               UpdateState{Committed: &InstalledVersion{Version: "0.6.1"}},
		SupervisorKind:       "systemd-user",
		SupervisorRunning:    true,
		LogPath:              "/home/demo/.dialtone/daemon.log",
		LogOpenableForAppend: false,
		LogHolders: []ProcessInfo{
			{
				PID:         7100,
				Name:        "node",
				StartTime:   "2026-11-29T01:00:00Z",
				CommandLine: "node /srv/kiosk/server.mjs --port 5180",
				WorkingDir:  "/srv/kiosk",
			},
			{
				PID:         7101,
				Name:        "python3",
				StartTime:   "2026-11-29T02:00:00Z",
				CommandLine: "python3 -m http.server 18799",
				WorkingDir:  "/tmp",
			},
		},
	}
	plan2 := Evaluate(logBlockedUnix, 9999)
	if !plan2.Stuck {
		t.Fatalf("expected stuck when node down and log blocked: %+v", plan2)
	}
	if len(plan2.ToStop) != 2 {
		t.Fatalf("expected 2 stop targets, got %+v", plan2.ToStop)
	}
	if len(plan2.ToRelaunch) != 1 || plan2.ToRelaunch[0].Process.PID != 7100 {
		t.Fatalf("expected node kiosk server relaunch only, got %+v", plan2.ToRelaunch)
	}
	if len(plan2.OneShotSkipped) != 1 || plan2.OneShotSkipped[0].Process.PID != 7101 {
		t.Fatalf("expected python3 http.server skipped as one-shot, got %+v", plan2.OneShotSkipped)
	}
}

func TestNeverStopListProtectsCriticalProcesses(t *testing.T) {
	snap := NodeSnapshot{
		Node:                 "node-win",
		TargetOS:             "windows",
		StagedVersion:        "0.6.1",
		NodeRunning:          false,
		Update:               UpdateState{Trial: &TrialVersion{Version: "0.6.1", Starts: 0}},
		SupervisorKind:       "windows-cmd",
		SupervisorPath:       `C:\Users\demo\.dialtone\start-dialtone.cmd`,
		SupervisorRunning:    true,
		SupervisorPIDs:       []int{2001},
		LogPath:              `C:\Users\demo\.dialtone\daemon.log`,
		LogOpenableForAppend: false,
		LogHolders: []ProcessInfo{
			{PID: 1, Name: "systemd", CommandLine: "/sbin/init"},
			{PID: 2001, Name: "cmd.exe", CommandLine: `cmd.exe /c "C:\Users\demo\.dialtone\start-dialtone.cmd"`},
			{PID: 2002, Name: "conhost.exe", CommandLine: `conhost.exe --headless cmd.exe /c "C:\Users\demo\.dialtone\start-dialtone.cmd"`},
			{PID: 2003, Name: "dialtone-task.exe", CommandLine: `C:\Users\demo\.dialtone\plugins\task\dialtone-task.exe serve`},
			{PID: 2004, Name: "dialtone-agent.exe", CommandLine: `C:\Users\demo\.dialtone\plugins\agent\dialtone-agent.exe serve`},
			{PID: 2005, Name: "chrome.exe", CommandLine: `"C:\Program Files\Google\Chrome\Application\chrome.exe" --kiosk`},
			{PID: 2006, Name: "SimpleRobotShow.exe", CommandLine: `C:\Apps\SimpleRobotShow\SimpleRobotShow.exe`},
			{PID: 9999, Name: "dialtone-cli.exe", CommandLine: `dialtone-cli.exe repair update`},
			{PID: 3001, Name: "node.exe", CommandLine: `node.exe C:\Users\demo\app\serve_static.mjs 5180`, WorkingDir: `C:\Users\demo\app`},
		},
	}

	plan := Evaluate(snap, 9999)
	if len(plan.ToStop) != 1 || plan.ToStop[0].PID != 3001 {
		t.Fatalf("expected ONLY PID 3001 in ToStop, got %+v", plan.ToStop)
	}
	if len(plan.NeverStopSkipped) != 8 {
		t.Fatalf("expected 8 never-stop skipped entries, got %d: %+v", len(plan.NeverStopSkipped), plan.NeverStopSkipped)
	}
}

func TestSecretRedaction(t *testing.T) {
	in := `node.exe server.mjs --api-token secret_abc123456 --gateway-token=supersecretvalue999 --secret dt-MySecretChannelKey123 DIALTONE_SECRET=dt-AnotherKey456 Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig ghp_1234567890abcdef1234567890abcdef1234`
	out := RedactSecrets(in)
	for _, leaked := range []string{
		"secret_abc123456",
		"supersecretvalue999",
		"dt-MySecretChannelKey123",
		"dt-AnotherKey456",
		"eyJhbGciOiJIUzI1NiJ9",
		"ghp_1234567890abcdef",
	} {
		if strings.Contains(out, leaked) {
			t.Fatalf("secret %q leaked in redacted output: %s", leaked, out)
		}
	}
	if !strings.Contains(out, "server.mjs") {
		t.Fatalf("expected non-secret command parts preserved: %s", out)
	}
}

func TestRelaunchCommandReconstruction(t *testing.T) {
	winProc := ProcessInfo{
		PID:         4002,
		Name:        "node.exe",
		CommandLine: `"C:\Program Files\nodejs\node.exe" "C:\Users\demo\my app\scripts\serve_static.mjs" 5180`,
		WorkingDir:  `C:\Users\demo\my app`,
	}
	specWin := BuildRelaunchSpec(winProc, "windows")
	if specWin.Executable != `C:\Program Files\nodejs\node.exe` {
		t.Fatalf("unexpected win exe: %q", specWin.Executable)
	}
	if len(specWin.Args) != 2 || specWin.Args[0] != `C:\Users\demo\my app\scripts\serve_static.mjs` || specWin.Args[1] != "5180" {
		t.Fatalf("unexpected win args: %#v", specWin.Args)
	}
	if specWin.WorkingDir != `C:\Users\demo\my app` {
		t.Fatalf("unexpected win cwd: %q", specWin.WorkingDir)
	}
	if !strings.Contains(specWin.DetachedPreview, "Win32_Process") {
		t.Fatalf("expected Win32_Process detached preview, got: %s", specWin.DetachedPreview)
	}

	unixProc := ProcessInfo{
		PID:         7100,
		Name:        "node",
		CommandLine: `/usr/local/bin/node "/srv/my kiosk/server.mjs" --port 5180`,
		WorkingDir:  "/srv/my kiosk",
	}
	specUnix := BuildRelaunchSpec(unixProc, "linux")
	if specUnix.Executable != "/usr/local/bin/node" {
		t.Fatalf("unexpected unix exe: %q", specUnix.Executable)
	}
	if len(specUnix.Args) != 3 || specUnix.Args[0] != "/srv/my kiosk/server.mjs" || specUnix.Args[2] != "5180" {
		t.Fatalf("unexpected unix args: %#v", specUnix.Args)
	}
	if !strings.Contains(specUnix.DetachedPreview, "setsid") || !strings.Contains(specUnix.DetachedPreview, "/dev/null") {
		t.Fatalf("expected setsid + /dev/null in unix detached preview, got: %s", specUnix.DetachedPreview)
	}
}

func TestParseLogPathFromSupervisorConfigs(t *testing.T) {
	cmdContent := "@echo off\r\nset DIALTONE_SUPERVISED=1\r\n:loop\r\n\"C:\\Users\\demo\\.dialtone\\bin\\dialtone.exe\" up --node alpha --listen 127.0.0.1:8788 >> \"C:\\Users\\demo\\.dialtone\\daemon.log\" 2>&1\r\ntimeout /t 2 /nobreak >nul\r\ngoto loop\r\n"
	gotCmd := ParseLogPathFromStartCmd(cmdContent)
	if gotCmd != `C:\Users\demo\.dialtone\daemon.log` {
		t.Fatalf("unexpected cmd log path: %q", gotCmd)
	}

	plistContent := `<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>com.timcash.dialtone</string>
  <key>StandardOutPath</key>
  <string>/Users/demo/.dialtone/daemon.log</string>
  <key>StandardErrorPath</key>
  <string>/Users/demo/.dialtone/daemon.log</string>
</dict>
</plist>`
	gotPlist := ParseLogPathFromLaunchdPlist(plistContent)
	if gotPlist != "/Users/demo/.dialtone/daemon.log" {
		t.Fatalf("unexpected plist log path: %q", gotPlist)
	}
}
