package main

import (
	"bytes"
	"context"
	"encoding/json"
	"strings"
	"testing"

	"github.com/timcash/dialtone/cli/internal/repair"
)

type fakeRepairRunner struct {
	snap            repair.NodeSnapshot
	afterSnap       repair.NodeSnapshot
	stoppedPIDs     []int
	startedService  bool
	relaunchedSpecs []repair.RelaunchSpec
	stopErr         error
	startErr        error
	relaunchErr     error
}

func (f *fakeRepairRunner) Inspect(_ context.Context, _ string) (repair.NodeSnapshot, bool, error) {
	return f.snap, true, nil
}

func (f *fakeRepairRunner) StopPIDs(_ context.Context, _ string, _ string, pids []int) error {
	if f.stopErr != nil {
		return f.stopErr
	}
	f.stoppedPIDs = append(f.stoppedPIDs, pids...)
	return nil
}

func (f *fakeRepairRunner) StartService(_ context.Context, _ string, _ string, _ string, _ string) error {
	if f.startErr != nil {
		return f.startErr
	}
	f.startedService = true
	return nil
}

func (f *fakeRepairRunner) WaitAndVerify(_ context.Context, _ string, _ string) (repair.NodeSnapshot, error) {
	return f.afterSnap, nil
}

func (f *fakeRepairRunner) RelaunchDetached(_ context.Context, _ string, _ string, spec repair.RelaunchSpec) (int, error) {
	if f.relaunchErr != nil {
		return 0, f.relaunchErr
	}
	f.relaunchedSpecs = append(f.relaunchedSpecs, spec)
	return 8800 + len(f.relaunchedSpecs), nil
}

func TestRepairUpdateDryRunAndHealthyExitCodes(t *testing.T) {
	orig := newRepairExecutor
	defer func() { newRepairExecutor = orig }()

	// 1. Healthy node -> exit 0, prints "healthy, version 0.6.1".
	healthyRunner := &fakeRepairRunner{
		snap: repair.NodeSnapshot{
			Node:           "node-alpha",
			TargetOS:       "windows",
			StagedVersion:  "0.6.1",
			RunningVersion: "0.6.1",
			NodeRunning:    true,
			Update:         repair.UpdateState{Committed: &repair.InstalledVersion{Version: "0.6.1"}},
			PeerSeen:       true,
			PeerCount:      5,
			PeerDetail:     "seen by 5 peers",
		},
	}
	newRepairExecutor = func(_ string) repair.Executor { return healthyRunner }

	var out, errBuf bytes.Buffer
	code := Execute([]string{"repair", "update", "--node", "node-alpha", "--dry-run"}, &out, &errBuf)
	if code != 0 {
		t.Fatalf("healthy dry-run exit=%d stdout=%s stderr=%s", code, out.String(), errBuf.String())
	}
	if !strings.Contains(out.String(), "healthy, version 0.6.1") {
		t.Fatalf("expected 'healthy, version 0.6.1' in output, got: %s", out.String())
	}

	// 2. Stuck node with --dry-run -> exit 2, changes nothing, prints redacted plan.
	stuckRunner := &fakeRepairRunner{
		snap: repair.NodeSnapshot{
			Node:                 "node-win",
			TargetOS:             "windows",
			StagedVersion:        "0.6.1",
			NodeRunning:          false,
			Update:               repair.UpdateState{Trial: &repair.TrialVersion{Version: "0.6.1", Starts: 0}, Committed: &repair.InstalledVersion{Version: "0.5.6"}},
			SupervisorKind:       "windows-cmd",
			SupervisorRunning:    true,
			SupervisorPIDs:       []int{100},
			LogPath:              `C:\Users\demo\.dialtone\daemon.log`,
			LogOpenableForAppend: false,
			LogHolders: []repair.ProcessInfo{
				{
					PID:         4001,
					Name:        "powershell.exe",
					StartTime:   "2026-11-27T10:00:00Z",
					CommandLine: `powershell.exe -Command "HttpListener --token TopSecretVal123"`,
					WorkingDir:  `C:\Users\demo`,
				},
				{
					PID:         4002,
					Name:        "node.exe",
					StartTime:   "2026-11-28T09:00:00Z",
					CommandLine: `node.exe C:\Users\demo\kiosk\scripts\serve_static.mjs 5180`,
					WorkingDir:  `C:\Users\demo\kiosk`,
				},
				{
					PID:         4003,
					Name:        "chrome.exe",
					StartTime:   "2026-11-28T08:00:00Z",
					CommandLine: `chrome.exe --kiosk`,
				},
			},
		},
	}
	newRepairExecutor = func(_ string) repair.Executor { return stuckRunner }

	out.Reset()
	errBuf.Reset()
	code = Execute([]string{"repair", "update", "--node", "node-win", "--dry-run"}, &out, &errBuf)
	if code != 2 {
		t.Fatalf("stuck dry-run expected exit 2, got %d stdout=%s stderr=%s", code, out.String(), errBuf.String())
	}
	if len(stuckRunner.stoppedPIDs) != 0 || len(stuckRunner.relaunchedSpecs) != 0 || stuckRunner.startedService {
		t.Fatalf("dry-run must change nothing: stopped=%v relaunched=%v started=%v", stuckRunner.stoppedPIDs, stuckRunner.relaunchedSpecs, stuckRunner.startedService)
	}
	if strings.Contains(out.String(), "TopSecretVal123") {
		t.Fatalf("dry-run leaked secret token: %s", out.String())
	}
	if !strings.Contains(out.String(), "4002") || !strings.Contains(out.String(), "never_stop_skipped") || !strings.Contains(out.String(), "one_shot_skipped") {
		t.Fatalf("dry-run output missing plan details: %s", out.String())
	}

	// 3. Stuck node live repair -> stops only 4001+4002 (never 4003 chrome), verifies 0.6.1 + peers, relaunches 4002 only.
	stuckRunner.afterSnap = repair.NodeSnapshot{
		Node:           "node-win",
		TargetOS:       "windows",
		StagedVersion:  "0.6.1",
		RunningVersion: "0.6.1",
		NodeRunning:    true,
		PeerSeen:       true,
		PeerCount:      6,
		PeerDetail:     "seen by 6 peers",
	}
	out.Reset()
	errBuf.Reset()
	code = Execute([]string{"repair", "update", "--node", "node-win", "--json"}, &out, &errBuf)
	if code != 0 {
		t.Fatalf("live repair expected exit 0, got %d stdout=%s stderr=%s", code, out.String(), errBuf.String())
	}
	var rep repair.RepairReport
	if err := json.Unmarshal(out.Bytes(), &rep); err != nil {
		t.Fatalf("unmarshal repair json: %v\n%s", err, out.String())
	}
	if rep.Status != "repaired" || !rep.Verified || !rep.PeersSeen || rep.Version != "0.6.1" {
		t.Fatalf("unexpected repair report: %+v", rep)
	}
	if len(stuckRunner.stoppedPIDs) != 2 {
		t.Fatalf("expected 2 stopped PIDs, got %v", stuckRunner.stoppedPIDs)
	}
	if len(stuckRunner.relaunchedSpecs) != 1 || stuckRunner.relaunchedSpecs[0].Process.PID != 4002 {
		t.Fatalf("expected only PID 4002 relaunched, got %+v", stuckRunner.relaunchedSpecs)
	}
}

func TestDoctorSuggestsRepairWhenStuck(t *testing.T) {
	orig := newRepairExecutor
	defer func() { newRepairExecutor = orig }()

	stuckRunner := &fakeRepairRunner{
		snap: repair.NodeSnapshot{
			Node:                 "node-win",
			TargetOS:             "windows",
			StagedVersion:        "0.6.1",
			NodeRunning:          false,
			Update:               repair.UpdateState{Trial: &repair.TrialVersion{Version: "0.6.1", Starts: 0}},
			LogPath:              `C:\Users\demo\.dialtone\daemon.log`,
			LogOpenableForAppend: false,
			PeerSeen:             false,
		},
	}
	newRepairExecutor = func(_ string) repair.Executor { return stuckRunner }

	var out, errBuf bytes.Buffer
	code := Execute([]string{"doctor", "--node", "node-win"}, &out, &errBuf)
	if code == 0 {
		t.Fatalf("expected doctor non-zero exit for stuck update, stdout=%s", out.String())
	}
	if !strings.Contains(out.String(), "dialtone repair update --node node-win") {
		t.Fatalf("expected doctor to suggest repair command, got: %s", out.String())
	}
}
