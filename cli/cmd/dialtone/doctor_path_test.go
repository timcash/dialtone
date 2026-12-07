package main

import (
	"bytes"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/timcash/dialtone/cli/internal/pathdoctor"
)

type cliFakePathStore struct {
	goos        string
	homeDir     string
	backupDir   string
	processPath string
	userPath    string
	existing    map[string]bool
	writes      int
	broadcasts  int
}

func (f *cliFakePathStore) OS() string                          { return f.goos }
func (f *cliFakePathStore) HomeDir() (string, error)            { return f.homeDir, nil }
func (f *cliFakePathStore) DirExists(path string) bool          { return f.existing[strings.ToLower(path)] }
func (f *cliFakePathStore) ProcessPath() string                 { return f.processPath }
func (f *cliFakePathStore) ReadUserPath() (string, bool, error) { return f.userPath, true, nil }
func (f *cliFakePathStore) WriteUserPath(value string) error {
	f.writes++
	f.userPath = value
	return nil
}
func (f *cliFakePathStore) BroadcastSettingChange() error {
	f.broadcasts++
	return nil
}
func (f *cliFakePathStore) BackupDir() (string, error) { return f.backupDir, nil }
func (f *cliFakePathStore) Now() time.Time             { return time.Date(2026, 12, 6, 23, 5, 0, 0, time.UTC) }

func TestDoctorPathCLIDryRunFixAndIdempotence(t *testing.T) {
	orig := newPathDoctorStore
	defer func() { newPathDoctorStore = orig }()

	home := `C:\Users\demo`
	backupDir := t.TempDir()
	cargoBin := `C:\Users\demo\.cargo\bin`
	platformTools := `C:\Users\demo\platform-tools`
	store := &cliFakePathStore{
		goos:        "windows",
		homeDir:     home,
		backupDir:   backupDir,
		processPath: `C:\Windows\System32`,
		userPath:    `C:\Users\demo\.local\bin`,
		existing: map[string]bool{
			strings.ToLower(cargoBin):      true,
			strings.ToLower(platformTools): true,
		},
	}
	newPathDoctorStore = func() pathdoctor.Store { return store }

	// 1. --dry-run previews without writing.
	var out, errBuf bytes.Buffer
	if code := Execute([]string{"doctor", "path", "--dry-run"}, &out, &errBuf); code != 0 {
		t.Fatalf("doctor path --dry-run exit=%d stderr=%s", code, errBuf.String())
	}
	if !strings.Contains(out.String(), cargoBin) || !strings.Contains(out.String(), platformTools) {
		t.Fatalf("dry-run output missing planned folders:\n%s", out.String())
	}
	if store.writes != 0 {
		t.Fatalf("dry-run wrote %d times", store.writes)
	}

	// 2. --fix writes backup and updates User PATH.
	out.Reset()
	errBuf.Reset()
	if code := Execute([]string{"doctor", "path", "--fix", "--json"}, &out, &errBuf); code != 0 {
		t.Fatalf("doctor path --fix exit=%d stderr=%s", code, errBuf.String())
	}
	var rep pathdoctor.Report
	if err := json.Unmarshal(out.Bytes(), &rep); err != nil {
		t.Fatalf("unmarshal report: %v\n%s", err, out.String())
	}
	if !rep.Changed || rep.Action != "fixed" || len(rep.Added) != 2 {
		t.Fatalf("unexpected fix report: %+v", rep)
	}
	if rep.BackupFile == "" || filepath.Dir(rep.BackupFile) != backupDir {
		t.Fatalf("unexpected backup file: %q", rep.BackupFile)
	}
	if b, err := os.ReadFile(rep.BackupFile); err != nil || string(b) != `C:\Users\demo\.local\bin` {
		t.Fatalf("unexpected backup content: %q err=%v", string(b), err)
	}

	// 3. Second --fix is idempotent.
	out.Reset()
	errBuf.Reset()
	if code := Execute([]string{"doctor", "path", "--fix", "--json"}, &out, &errBuf); code != 0 {
		t.Fatalf("second doctor path --fix exit=%d stderr=%s", code, errBuf.String())
	}
	var rep2 pathdoctor.Report
	if err := json.Unmarshal(out.Bytes(), &rep2); err != nil {
		t.Fatalf("unmarshal second report: %v\n%s", err, out.String())
	}
	if rep2.Changed || rep2.Action != "noop" || store.writes != 1 {
		t.Fatalf("expected idempotent noop, got rep=%+v writes=%d", rep2, store.writes)
	}
}
