package logs

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"time"
)

// StepRecord captures the outcome and log path for one test or workflow step.
type StepRecord struct {
	ID         string `json:"id"`
	Command    string `json:"command"`
	Status     string `json:"status"`
	ExitCode   int    `json:"exit_code"`
	DurationMs int64  `json:"duration_ms"`
	LogFile    string `json:"log_file"`
	Error      string `json:"error,omitempty"`
}

// RunState is written to logs/state.json and logs/<run-id>.json.
type RunState struct {
	Schema     string       `json:"schema"`
	RunID      string       `json:"run_id"`
	StartedAt  string       `json:"started_at"`
	FinishedAt string       `json:"finished_at,omitempty"`
	Status     string       `json:"status"`
	Steps      []StepRecord `json:"steps"`
}

// Recorder manages immutable per-run logs under logs/.
type Recorder struct {
	Dir   string
	State RunState
}

// NewRecorder creates logs/ and initializes a new RunState.
func NewRecorder(logsDir, prefix string) (*Recorder, error) {
	if err := os.MkdirAll(logsDir, 0o755); err != nil {
		return nil, fmt.Errorf("create logs dir %s: %w", logsDir, err)
	}
	now := time.Now().UTC()
	if prefix == "" {
		prefix = "run"
	}
	runID := fmt.Sprintf("%s-%s", sanitizeName(prefix), now.Format("20060102-150405"))
	rec := &Recorder{
		Dir: logsDir,
		State: RunState{
			Schema:    "dialtone.logs.v1",
			RunID:     runID,
			StartedAt: now.Format(time.RFC3339),
			Status:    "running",
			Steps:     []StepRecord{},
		},
	}
	if err := rec.flush(); err != nil {
		return nil, err
	}
	return rec, nil
}

// WriteStepLog writes a step's raw output to logs/<id>.log and records metadata.
func (r *Recorder) WriteStepLog(id, command, output string, exitCode int, duration time.Duration, runErr error) (StepRecord, error) {
	safeID := sanitizeName(id)
	logName := safeID + ".log"
	logPath := filepath.Join(r.Dir, logName)
	if err := os.WriteFile(logPath, []byte(output), 0o644); err != nil {
		return StepRecord{}, fmt.Errorf("write log %s: %w", logPath, err)
	}
	status := "pass"
	errMsg := ""
	if runErr != nil || exitCode != 0 {
		status = "fail"
		if runErr != nil {
			errMsg = runErr.Error()
		}
	}
	rec := StepRecord{
		ID:         safeID,
		Command:    command,
		Status:     status,
		ExitCode:   exitCode,
		DurationMs: duration.Milliseconds(),
		LogFile:    logName,
		Error:      errMsg,
	}
	metaPath := filepath.Join(r.Dir, safeID+".json")
	if err := writeJSONFile(metaPath, rec); err != nil {
		return rec, err
	}
	r.State.Steps = append(r.State.Steps, rec)
	if err := r.flush(); err != nil {
		return rec, err
	}
	return rec, nil
}

// Finish marks the run complete and flushes logs/state.json and logs/<run-id>.json.
func (r *Recorder) Finish(passed bool) error {
	r.State.FinishedAt = time.Now().UTC().Format(time.RFC3339)
	if passed {
		r.State.Status = "pass"
	} else {
		r.State.Status = "fail"
	}
	if err := writeJSONFile(filepath.Join(r.Dir, r.State.RunID+".json"), r.State); err != nil {
		return err
	}
	return r.flush()
}

func (r *Recorder) flush() error {
	return writeJSONFile(filepath.Join(r.Dir, "state.json"), r.State)
}

func writeJSONFile(path string, v any) error {
	b, err := json.MarshalIndent(v, "", "  ")
	if err != nil {
		return fmt.Errorf("marshal %s: %w", path, err)
	}
	b = append(b, '\n')
	if err := os.WriteFile(path, b, 0o644); err != nil {
		return fmt.Errorf("write %s: %w", path, err)
	}
	return nil
}

func sanitizeName(s string) string {
	var b strings.Builder
	for _, r := range strings.ToLower(strings.TrimSpace(s)) {
		switch {
		case r >= 'a' && r <= 'z', r >= '0' && r <= '9', r == '-', r == '_':
			b.WriteRune(r)
		default:
			b.WriteByte('-')
		}
	}
	out := strings.Trim(b.String(), "-")
	if out == "" {
		return "step"
	}
	return out
}
