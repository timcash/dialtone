package pathdoctor

import (
	"bytes"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"
)

type fakeStore struct {
	goos           string
	homeDir        string
	backupDir      string
	processPath    string
	userPath       string
	userPathExists bool
	dirExistsFn    func(string) bool
	now            time.Time

	writeCalls     int
	writtenValues  []string
	broadcastCalls int
	writeErr       error
	broadcastErr   error
}

func (f *fakeStore) OS() string { return f.goos }

func (f *fakeStore) HomeDir() (string, error) { return f.homeDir, nil }

func (f *fakeStore) DirExists(path string) bool {
	if f.dirExistsFn != nil {
		return f.dirExistsFn(path)
	}
	info, err := os.Stat(path)
	return err == nil && info.IsDir()
}

func (f *fakeStore) ProcessPath() string { return f.processPath }

func (f *fakeStore) ReadUserPath() (string, bool, error) {
	return f.userPath, f.userPathExists, nil
}

func (f *fakeStore) WriteUserPath(value string) error {
	f.writeCalls++
	if f.writeErr != nil {
		return f.writeErr
	}
	f.writtenValues = append(f.writtenValues, value)
	f.userPath = value
	f.userPathExists = true
	return nil
}

func (f *fakeStore) BroadcastSettingChange() error {
	f.broadcastCalls++
	return f.broadcastErr
}

func (f *fakeStore) BackupDir() (string, error) { return f.backupDir, nil }

func (f *fakeStore) Now() time.Time {
	if f.now.IsZero() {
		return time.Date(2026, 12, 6, 23, 0, 0, 0, time.UTC)
	}
	return f.now
}

func makeDir(t *testing.T, parts ...string) string {
	t.Helper()
	p := filepath.Join(parts...)
	if err := os.MkdirAll(p, 0o755); err != nil {
		t.Fatalf("mkdir %s: %v", p, err)
	}
	return p
}

func TestMissingFolderDetectionWindows(t *testing.T) {
	home := t.TempDir()
	cargoBin := makeDir(t, home, ".cargo", "bin")
	platformTools := makeDir(t, home, "platform-tools")
	localBin := makeDir(t, home, ".local", "bin")
	// Intentionally do NOT create go\bin on disk.

	winHome := strings.ReplaceAll(home, "/", `\`)
	wantCargo := joinOS("windows", winHome, ".cargo", "bin")
	wantPlatform := joinOS("windows", winHome, "platform-tools")
	wantLocal := joinOS("windows", winHome, ".local", "bin")

	store := &fakeStore{
		goos:           "windows",
		homeDir:        winHome,
		backupDir:      t.TempDir(),
		userPath:       `C:\Tools\Bin;%USERPROFILE%\.local\bin\`,
		userPathExists: true,
		processPath:    wantCargo + ";" + strings.ToUpper(wantLocal),
		dirExistsFn: func(p string) bool {
			// Map Windows-formatted path back to temp dir check on any host OS.
			norm := strings.ToLower(strings.ReplaceAll(p, `\`, "/"))
			for _, created := range []string{cargoBin, platformTools, localBin} {
				if norm == strings.ToLower(strings.ReplaceAll(created, `\`, "/")) {
					return true
				}
			}
			return false
		},
	}

	rep, err := Run(store, Options{})
	if err != nil {
		t.Fatalf("Run failed: %v", err)
	}
	if rep.Action != "report" || rep.Changed {
		t.Fatalf("expected report/unchanged, got action=%q changed=%v", rep.Action, rep.Changed)
	}
	wantMissUser := []string{wantCargo, wantPlatform}
	if !reflect.DeepEqual(rep.MissingFromUserPath, wantMissUser) {
		t.Fatalf("MissingFromUserPath = %v, want %v", rep.MissingFromUserPath, wantMissUser)
	}
	wantMissProc := []string{wantPlatform}
	if !reflect.DeepEqual(rep.MissingFromProcessPath, wantMissProc) {
		t.Fatalf("MissingFromProcessPath = %v, want %v", rep.MissingFromProcessPath, wantMissProc)
	}
	if store.writeCalls != 0 || store.broadcastCalls != 0 {
		t.Fatalf("report must not write or broadcast: writes=%d broadcasts=%d", store.writeCalls, store.broadcastCalls)
	}
}

func TestDryRunPlansWithoutWriting(t *testing.T) {
	home := t.TempDir()
	backupDir := t.TempDir()
	cargoBin := makeDir(t, home, ".cargo", "bin")
	platformTools := makeDir(t, home, "platform-tools")

	winHome := strings.ReplaceAll(home, "/", `\`)
	wantCargo := joinOS("windows", winHome, ".cargo", "bin")
	wantPlatform := joinOS("windows", winHome, "platform-tools")
	origUserPath := `C:\Existing\First;%LOCALAPPDATA%\Apps\Bin`

	store := &fakeStore{
		goos:           "windows",
		homeDir:        winHome,
		backupDir:      backupDir,
		userPath:       origUserPath,
		userPathExists: true,
		processPath:    origUserPath,
		dirExistsFn: func(p string) bool {
			norm := strings.ToLower(strings.ReplaceAll(p, `\`, "/"))
			for _, created := range []string{cargoBin, platformTools} {
				if norm == strings.ToLower(strings.ReplaceAll(created, `\`, "/")) {
					return true
				}
			}
			return false
		},
	}

	for _, opts := range []Options{{DryRun: true}, {Fix: true, DryRun: true}} {
		rep, err := Run(store, opts)
		if err != nil {
			t.Fatalf("Run(%+v) failed: %v", opts, err)
		}
		if rep.Action != "dry-run" || rep.Changed {
			t.Fatalf("expected dry-run/unchanged, got %+v", rep)
		}
		wantPlanned := []string{wantCargo, wantPlatform}
		if !reflect.DeepEqual(rep.PlannedAdditions, wantPlanned) {
			t.Fatalf("PlannedAdditions = %v, want %v", rep.PlannedAdditions, wantPlanned)
		}
		wantUpdated := origUserPath + ";" + wantCargo + ";" + wantPlatform
		if rep.UpdatedUserPath != wantUpdated {
			t.Fatalf("UpdatedUserPath = %q, want %q", rep.UpdatedUserPath, wantUpdated)
		}
		if rep.BackupFile != "" {
			t.Fatalf("dry-run must not write backup, got %q", rep.BackupFile)
		}
	}

	if store.writeCalls != 0 || store.broadcastCalls != 0 {
		t.Fatalf("dry-run must not write registry or broadcast: writes=%d broadcasts=%d", store.writeCalls, store.broadcastCalls)
	}
	entries, err := os.ReadDir(backupDir)
	if err != nil {
		t.Fatalf("ReadDir backupDir: %v", err)
	}
	if len(entries) != 0 {
		t.Fatalf("dry-run must leave backup dir empty, found %d files", len(entries))
	}
}

func TestFixWritesBackupAppendsPreservingOrderAndIsIdempotent(t *testing.T) {
	home := t.TempDir()
	backupDir := t.TempDir()
	cargoBin := makeDir(t, home, ".cargo", "bin")
	platformTools := makeDir(t, home, "platform-tools")
	goBin := makeDir(t, home, "go", "bin")

	winHome := strings.ReplaceAll(home, "/", `\`)
	wantCargo := joinOS("windows", winHome, ".cargo", "bin")
	wantPlatform := joinOS("windows", winHome, "platform-tools")
	wantGo := joinOS("windows", winHome, "go", "bin")

	origUserPath := `C:\Existing\First;` + wantGo + `;%LOCALAPPDATA%\Tool\Bin\`
	store := &fakeStore{
		goos:           "windows",
		homeDir:        winHome,
		backupDir:      backupDir,
		userPath:       origUserPath,
		userPathExists: true,
		processPath:    `C:\Windows\System32`,
		dirExistsFn: func(p string) bool {
			norm := strings.ToLower(strings.ReplaceAll(p, `\`, "/"))
			for _, created := range []string{cargoBin, platformTools, goBin} {
				if norm == strings.ToLower(strings.ReplaceAll(created, `\`, "/")) {
					return true
				}
			}
			return false
		},
	}

	// First --fix writes backup, updates HKCU\Environment Path, and broadcasts WM_SETTINGCHANGE.
	rep1, err := Run(store, Options{Fix: true})
	if err != nil {
		t.Fatalf("first Run(--fix) failed: %v", err)
	}
	if rep1.Action != "fixed" || !rep1.Changed {
		t.Fatalf("expected fixed/changed, got action=%q changed=%v", rep1.Action, rep1.Changed)
	}
	wantAdded := []string{wantCargo, wantPlatform}
	if !reflect.DeepEqual(rep1.Added, wantAdded) {
		t.Fatalf("Added = %v, want %v", rep1.Added, wantAdded)
	}
	wantUpdated := origUserPath + ";" + wantCargo + ";" + wantPlatform
	if store.userPath != wantUpdated || rep1.UpdatedUserPath != wantUpdated {
		t.Fatalf("updated User PATH = %q, want %q", store.userPath, wantUpdated)
	}
	if store.writeCalls != 1 || store.broadcastCalls != 1 {
		t.Fatalf("expected 1 write and 1 broadcast, got writes=%d broadcasts=%d", store.writeCalls, store.broadcastCalls)
	}
	if rep1.BackupFile == "" {
		t.Fatal("expected BackupFile path to be set")
	}
	if !strings.HasPrefix(rep1.BackupFile, backupDir) {
		t.Fatalf("BackupFile %q is not inside backupDir %q", rep1.BackupFile, backupDir)
	}
	backupBytes, err := os.ReadFile(rep1.BackupFile)
	if err != nil {
		t.Fatalf("read backup file: %v", err)
	}
	if string(backupBytes) != origUserPath {
		t.Fatalf("backup contents = %q, want %q", string(backupBytes), origUserPath)
	}

	var formatted bytes.Buffer
	FormatReport(&formatted, rep1)
	if !strings.Contains(formatted.String(), rep1.BackupFile) {
		t.Fatalf("formatted report must print backup path %q, got:\n%s", rep1.BackupFile, formatted.String())
	}

	// Second --fix must be idempotent: no write, no second backup, no broadcast.
	rep2, err := Run(store, Options{Fix: true})
	if err != nil {
		t.Fatalf("second Run(--fix) failed: %v", err)
	}
	if rep2.Action != "noop" || rep2.Changed {
		t.Fatalf("expected noop/unchanged on second run, got action=%q changed=%v", rep2.Action, rep2.Changed)
	}
	if store.writeCalls != 1 || store.broadcastCalls != 1 {
		t.Fatalf("second --fix must not write or broadcast again: writes=%d broadcasts=%d", store.writeCalls, store.broadcastCalls)
	}
	if rep2.BackupFile != "" {
		t.Fatalf("second --fix must not write another backup, got %q", rep2.BackupFile)
	}
	if store.userPath != wantUpdated {
		t.Fatalf("second --fix altered User PATH: got %q, want %q", store.userPath, wantUpdated)
	}
}

func TestMergeAndDedupePaths(t *testing.T) {
	home := `C:\Users\demo`
	daemon := `C:\Daemon\Bin;C:\Windows\System32\;` + `"C:\Program Files\Git\cmd"`
	machine := `c:\windows\system32;C:\Program Files\Go\bin;;C:\Program Files\Git\cmd\`
	user := `%USERPROFILE%\.cargo\bin;C:\Users\demo\.cargo\bin\;C:\Users\demo\platform-tools`

	got := MergeAndDedupePaths("windows", home, daemon, machine, user)
	want := strings.Join([]string{
		`C:\Daemon\Bin`,
		`C:\Windows\System32\`,
		`"C:\Program Files\Git\cmd"`,
		`C:\Program Files\Go\bin`,
		`%USERPROFILE%\.cargo\bin`,
		`C:\Users\demo\platform-tools`,
	}, ";")
	if got != want {
		t.Fatalf("MergeAndDedupePaths(windows) =\n  %q\nwant:\n  %q", got, want)
	}

	gotUnix := MergeAndDedupePaths("linux", "/home/dev", "/usr/local/bin:~/.cargo/bin", "$HOME/.cargo/bin/:/home/dev/go/bin")
	wantUnix := "/usr/local/bin:~/.cargo/bin:/home/dev/go/bin"
	if gotUnix != wantUnix {
		t.Fatalf("MergeAndDedupePaths(linux) = %q, want %q", gotUnix, wantUnix)
	}
}

func TestNonWindowsReportsAndNeverModifies(t *testing.T) {
	home := "/home/dev"
	existing := map[string]bool{
		"/home/dev/.cargo/bin": true,
		"/home/dev/.local/bin": true,
	}
	store := &fakeStore{
		goos:        "linux",
		homeDir:     home,
		backupDir:   t.TempDir(),
		processPath: "/usr/bin:$HOME/.local/bin/",
		dirExistsFn: func(p string) bool { return existing[p] },
	}

	rep, err := Run(store, Options{Fix: true})
	if err != nil {
		t.Fatalf("non-Windows Run failed: %v", err)
	}
	if rep.Action != "report" || rep.Changed {
		t.Fatalf("non-Windows must be report-only: action=%q changed=%v", rep.Action, rep.Changed)
	}
	if len(rep.Folders) != 3 {
		t.Fatalf("non-Windows should check 3 known tool folders, got %d: %+v", len(rep.Folders), rep.Folders)
	}
	wantMiss := []string{"/home/dev/.cargo/bin"}
	if !reflect.DeepEqual(rep.MissingFromProcessPath, wantMiss) {
		t.Fatalf("MissingFromProcessPath = %v, want %v", rep.MissingFromProcessPath, wantMiss)
	}
	if store.writeCalls != 0 || store.broadcastCalls != 0 || rep.BackupFile != "" {
		t.Fatalf("non-Windows must not write or backup: writes=%d broadcasts=%d backup=%q", store.writeCalls, store.broadcastCalls, rep.BackupFile)
	}
}
