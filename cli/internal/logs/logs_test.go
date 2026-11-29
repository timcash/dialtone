package logs

import (
	"encoding/json"
	"os"
	"path/filepath"
	"testing"
	"time"
)

func TestRecorderWritesStateAndStepLogs(t *testing.T) {
	dir := filepath.Join(t.TempDir(), "logs")
	rec, err := NewRecorder(dir, "test")
	if err != nil {
		t.Fatalf("NewRecorder: %v", err)
	}
	step, err := rec.WriteStepLog("unit-check", "go test ./...", "ok\n", 0, 25*time.Millisecond, nil)
	if err != nil {
		t.Fatalf("WriteStepLog: %v", err)
	}
	if step.Status != "pass" || step.LogFile != "unit-check.log" {
		t.Fatalf("unexpected step record: %+v", step)
	}
	if err := rec.Finish(true); err != nil {
		t.Fatalf("Finish: %v", err)
	}
	raw, err := os.ReadFile(filepath.Join(dir, "state.json"))
	if err != nil {
		t.Fatalf("read state.json: %v", err)
	}
	var state RunState
	if err := json.Unmarshal(raw, &state); err != nil {
		t.Fatalf("unmarshal state.json: %v", err)
	}
	if state.Status != "pass" || len(state.Steps) != 1 {
		t.Fatalf("unexpected run state: %+v", state)
	}
	logRaw, err := os.ReadFile(filepath.Join(dir, "unit-check.log"))
	if err != nil || string(logRaw) != "ok\n" {
		t.Fatalf("unexpected step log: %q err=%v", string(logRaw), err)
	}
}
