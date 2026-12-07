package pathdoctor

import (
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strings"
	"time"
)

const ReportSchema = "dialtone.doctor.path.v1"

// Store abstracts OS environment, filesystem, registry, and backup paths so
// pathdoctor can be unit-tested without touching the real Windows registry.
type Store interface {
	OS() string
	HomeDir() (string, error)
	DirExists(path string) bool
	ProcessPath() string
	ReadUserPath() (value string, exists bool, err error)
	WriteUserPath(value string) error
	BroadcastSettingChange() error
	BackupDir() (string, error)
	Now() time.Time
}

// Options controls doctor path behavior.
type Options struct {
	Fix    bool
	DryRun bool
}

// FolderStatus describes one known tool folder's presence on disk and in PATH.
type FolderStatus struct {
	Path                   string `json:"path"`
	Exists                 bool   `json:"exists"`
	InUserPath             bool   `json:"in_user_path"`
	InProcessPath          bool   `json:"in_process_path"`
	MissingFromUserPath    bool   `json:"missing_from_user_path"`
	MissingFromProcessPath bool   `json:"missing_from_process_path"`
}

// Report is the structured result of a doctor path inspection or fix.
type Report struct {
	Schema                 string         `json:"schema"`
	OS                     string         `json:"os"`
	Folders                []FolderStatus `json:"folders"`
	MissingFromUserPath    []string       `json:"missing_from_user_path,omitempty"`
	MissingFromProcessPath []string       `json:"missing_from_process_path,omitempty"`
	Action                 string         `json:"action"`
	Changed                bool           `json:"changed"`
	PlannedAdditions       []string       `json:"planned_additions,omitempty"`
	Added                  []string       `json:"added,omitempty"`
	PreviousUserPath       string         `json:"previous_user_path,omitempty"`
	UpdatedUserPath        string         `json:"updated_user_path,omitempty"`
	BackupFile             string         `json:"backup_file,omitempty"`
	BroadcastAttempted     bool           `json:"broadcast_attempted,omitempty"`
	BroadcastError         string         `json:"broadcast_error,omitempty"`
	Note                   string         `json:"note,omitempty"`
}

// KnownToolFolders returns the ordered list of standard user tool folders for goos.
func KnownToolFolders(goos, homeDir string) []string {
	if goos == "windows" {
		return []string{
			joinOS(goos, homeDir, ".cargo", "bin"),
			joinOS(goos, homeDir, "platform-tools"),
			joinOS(goos, homeDir, "go", "bin"),
			joinOS(goos, homeDir, ".local", "bin"),
		}
	}
	return []string{
		joinOS(goos, homeDir, ".cargo", "bin"),
		joinOS(goos, homeDir, "go", "bin"),
		joinOS(goos, homeDir, ".local", "bin"),
	}
}

func joinOS(goos string, elems ...string) string {
	sep := "/"
	if goos == "windows" {
		sep = `\`
	}
	var cleaned []string
	for i, e := range elems {
		if e == "" {
			continue
		}
		if goos == "windows" {
			e = strings.ReplaceAll(e, "/", `\`)
		} else {
			e = strings.ReplaceAll(e, `\`, "/")
		}
		if i == 0 {
			if goos == "windows" {
				if !(len(e) == 3 && e[1] == ':' && e[2] == '\\') {
					e = strings.TrimRight(e, `\`)
				}
			} else if e != "/" {
				e = strings.TrimRight(e, "/")
			}
		} else {
			e = strings.Trim(e, sep)
		}
		if e != "" {
			cleaned = append(cleaned, e)
		}
	}
	if len(cleaned) == 0 {
		return ""
	}
	out := cleaned[0]
	for _, part := range cleaned[1:] {
		if strings.HasSuffix(out, sep) {
			out += part
		} else {
			out += sep + part
		}
	}
	return out
}

func pathSeparator(goos string) string {
	if goos == "windows" {
		return ";"
	}
	return ":"
}

// SplitPath splits a PATH string into non-empty raw entries for goos.
func SplitPath(raw, goos string) []string {
	if raw == "" {
		return nil
	}
	sep := pathSeparator(goos)
	parts := strings.Split(raw, sep)
	out := make([]string, 0, len(parts))
	for _, p := range parts {
		trimmed := strings.TrimSpace(p)
		if trimmed == "" || trimmed == `""` {
			continue
		}
		out = append(out, trimmed)
	}
	return out
}

// NormalizePathEntry returns a canonical comparison key for a single PATH entry.
func NormalizePathEntry(entry, homeDir, goos string) string {
	s := strings.TrimSpace(entry)
	if len(s) >= 2 && s[0] == '"' && s[len(s)-1] == '"' {
		s = strings.TrimSpace(s[1 : len(s)-1])
	}
	if s == "" {
		return ""
	}
	if goos == "windows" {
		if homeDir != "" {
			s = replacePrefixFold(s, "%USERPROFILE%", homeDir)
		}
		s = strings.ReplaceAll(s, "/", `\`)
		isUNC := strings.HasPrefix(s, `\\`)
		for strings.Contains(s, `\\`) {
			s = strings.ReplaceAll(s, `\\`, `\`)
		}
		if isUNC {
			s = `\` + s
		}
		for len(s) > 1 && strings.HasSuffix(s, `\`) {
			if len(s) == 3 && s[1] == ':' {
				break
			}
			s = strings.TrimSuffix(s, `\`)
		}
		return strings.ToLower(s)
	}

	if homeDir != "" {
		cleanHome := strings.TrimRight(homeDir, "/")
		switch {
		case s == "~":
			s = cleanHome
		case strings.HasPrefix(s, "~/"):
			s = cleanHome + s[1:]
		case s == "$HOME":
			s = cleanHome
		case strings.HasPrefix(s, "$HOME/"):
			s = cleanHome + s[len("$HOME"):]
		case s == "${HOME}":
			s = cleanHome
		case strings.HasPrefix(s, "${HOME}/"):
			s = cleanHome + s[len("${HOME}"):]
		}
	}
	for strings.Contains(s, "//") {
		s = strings.ReplaceAll(s, "//", "/")
	}
	if len(s) > 1 {
		s = strings.TrimRight(s, "/")
	}
	return s
}

func replacePrefixFold(s, prefix, replacement string) string {
	if len(s) < len(prefix) {
		return s
	}
	if strings.EqualFold(s[:len(prefix)], prefix) {
		rest := s[len(prefix):]
		if rest == "" || rest[0] == '\\' || rest[0] == '/' {
			return replacement + rest
		}
	}
	return s
}

// ContainsPath reports whether target appears in rawPath for goos.
func ContainsPath(rawPath, target, homeDir, goos string) bool {
	want := NormalizePathEntry(target, homeDir, goos)
	if want == "" {
		return false
	}
	for _, entry := range SplitPath(rawPath, goos) {
		if NormalizePathEntry(entry, homeDir, goos) == want {
			return true
		}
	}
	return false
}

// AppendMissingPaths appends only entries from candidates that are not already
// present in existing, preserving every existing entry and its exact order.
func AppendMissingPaths(existing string, candidates []string, homeDir, goos string) (string, []string) {
	seen := make(map[string]struct{})
	for _, entry := range SplitPath(existing, goos) {
		if key := NormalizePathEntry(entry, homeDir, goos); key != "" {
			seen[key] = struct{}{}
		}
	}
	var added []string
	for _, cand := range candidates {
		trimmed := strings.TrimSpace(cand)
		key := NormalizePathEntry(trimmed, homeDir, goos)
		if key == "" {
			continue
		}
		if _, ok := seen[key]; ok {
			continue
		}
		seen[key] = struct{}{}
		added = append(added, trimmed)
	}
	if len(added) == 0 {
		return existing, nil
	}
	sep := pathSeparator(goos)
	base := strings.TrimRight(existing, sep)
	if base == "" {
		return strings.Join(added, sep), added
	}
	return base + sep + strings.Join(added, sep), added
}

// MergeAndDedupePaths merges multiple PATH strings in priority order, removing
// empty and duplicate entries while keeping the first occurrence of each path.
func MergeAndDedupePaths(goos, homeDir string, lists ...string) string {
	seen := make(map[string]struct{})
	var merged []string
	for _, list := range lists {
		for _, entry := range SplitPath(list, goos) {
			key := NormalizePathEntry(entry, homeDir, goos)
			if key == "" {
				continue
			}
			if _, ok := seen[key]; ok {
				continue
			}
			seen[key] = struct{}{}
			merged = append(merged, entry)
		}
	}
	return strings.Join(merged, pathSeparator(goos))
}

// Run inspects known tool folders and optionally updates the Windows User PATH.
func Run(store Store, opts Options) (*Report, error) {
	if store == nil {
		return nil, errors.New("pathdoctor store is nil")
	}
	goos := store.OS()
	homeDir, err := store.HomeDir()
	if err != nil {
		return nil, fmt.Errorf("resolve home directory: %w", err)
	}
	if strings.TrimSpace(homeDir) == "" {
		return nil, errors.New("home directory is empty")
	}

	known := KnownToolFolders(goos, homeDir)
	procPath := store.ProcessPath()

	var userPath string
	if goos == "windows" {
		userPath, _, err = store.ReadUserPath()
		if err != nil {
			return nil, fmt.Errorf("read HKCU\\Environment Path: %w", err)
		}
	}

	rep := &Report{
		Schema:  ReportSchema,
		OS:      goos,
		Folders: make([]FolderStatus, 0, len(known)),
	}

	for _, folder := range known {
		exists := store.DirExists(folder)
		inProc := ContainsPath(procPath, folder, homeDir, goos)
		inUser := false
		if goos == "windows" {
			inUser = ContainsPath(userPath, folder, homeDir, goos)
		}
		missUser := goos == "windows" && exists && !inUser
		missProc := exists && !inProc

		rep.Folders = append(rep.Folders, FolderStatus{
			Path:                   folder,
			Exists:                 exists,
			InUserPath:             inUser,
			InProcessPath:          inProc,
			MissingFromUserPath:    missUser,
			MissingFromProcessPath: missProc,
		})
		if missUser {
			rep.MissingFromUserPath = append(rep.MissingFromUserPath, folder)
		}
		if missProc {
			rep.MissingFromProcessPath = append(rep.MissingFromProcessPath, folder)
		}
	}

	if goos != "windows" {
		rep.Action = "report"
		rep.Changed = false
		if opts.Fix || opts.DryRun {
			rep.Note = "non-Windows OS: report only; no files or environment settings modified"
		}
		return rep, nil
	}

	updatedUserPath, toAdd := AppendMissingPaths(userPath, rep.MissingFromUserPath, homeDir, goos)

	if opts.DryRun {
		rep.Action = "dry-run"
		rep.Changed = false
		rep.PreviousUserPath = userPath
		rep.UpdatedUserPath = updatedUserPath
		rep.PlannedAdditions = toAdd
		if len(toAdd) == 0 {
			rep.Note = "User PATH already contains all existing known tool folders; no changes planned"
		} else {
			rep.Note = "dry-run: no backup written and no registry changes made"
		}
		return rep, nil
	}

	if !opts.Fix {
		rep.Action = "report"
		rep.Changed = false
		rep.PlannedAdditions = toAdd
		if len(toAdd) > 0 {
			rep.Note = "run 'dialtone doctor path --dry-run' to preview or 'dialtone doctor path --fix' to append missing folders to User PATH"
		}
		return rep, nil
	}

	if len(toAdd) == 0 {
		rep.Action = "noop"
		rep.Changed = false
		rep.PreviousUserPath = userPath
		rep.UpdatedUserPath = userPath
		rep.Note = "User PATH already contains all existing known tool folders; nothing changed"
		return rep, nil
	}

	backupPath, err := writeUserPathBackup(store, userPath)
	if err != nil {
		return nil, fmt.Errorf("write User PATH backup before modifying registry: %w", err)
	}
	rep.BackupFile = backupPath

	if err := store.WriteUserPath(updatedUserPath); err != nil {
		return nil, fmt.Errorf("write HKCU\\Environment Path (backup saved at %s): %w", backupPath, err)
	}

	rep.BroadcastAttempted = true
	if err := store.BroadcastSettingChange(); err != nil {
		rep.BroadcastError = err.Error()
	}

	rep.Action = "fixed"
	rep.Changed = true
	rep.Added = toAdd
	rep.PreviousUserPath = userPath
	rep.UpdatedUserPath = updatedUserPath
	return rep, nil
}

func writeUserPathBackup(store Store, previousValue string) (string, error) {
	backupDir, err := store.BackupDir()
	if err != nil {
		return "", err
	}
	if strings.TrimSpace(backupDir) == "" {
		return "", errors.New("backup directory is empty")
	}
	if err := os.MkdirAll(backupDir, 0o700); err != nil {
		return "", fmt.Errorf("create backup directory %s: %w", backupDir, err)
	}
	stamp := store.Now().UTC().Format("20060102-150405Z")
	baseName := fmt.Sprintf("user-path-backup-%s.txt", stamp)
	path := filepath.Join(backupDir, baseName)
	for i := 1; i < 1000; i++ {
		if _, err := os.Stat(path); os.IsNotExist(err) {
			break
		}
		path = filepath.Join(backupDir, fmt.Sprintf("user-path-backup-%s-%d.txt", stamp, i))
	}
	if err := os.WriteFile(path, []byte(previousValue), 0o600); err != nil {
		return "", err
	}
	return path, nil
}

// FormatReport renders a concise human-readable report to w.
func FormatReport(w io.Writer, rep *Report) {
	_, _ = fmt.Fprintf(w, "doctor path os=%s action=%s\n", rep.OS, rep.Action)
	for _, f := range rep.Folders {
		tag := "OK"
		switch {
		case !f.Exists:
			tag = "SKIP"
		case f.MissingFromUserPath || f.MissingFromProcessPath:
			tag = "MISS"
		}
		if rep.OS == "windows" {
			_, _ = fmt.Fprintf(
				w,
				"  [%-4s] %s (exists=%v user_path=%v process_path=%v)\n",
				tag,
				f.Path,
				f.Exists,
				f.InUserPath,
				f.InProcessPath,
			)
		} else {
			_, _ = fmt.Fprintf(
				w,
				"  [%-4s] %s (exists=%v process_path=%v)\n",
				tag,
				f.Path,
				f.Exists,
				f.InProcessPath,
			)
		}
	}
	if rep.OS == "windows" {
		_, _ = fmt.Fprintf(w, "missing from User PATH: %s\n", formatListOrNone(rep.MissingFromUserPath))
	}
	_, _ = fmt.Fprintf(w, "missing from process PATH: %s\n", formatListOrNone(rep.MissingFromProcessPath))

	if rep.BackupFile != "" {
		_, _ = fmt.Fprintf(w, "backup file: %s\n", rep.BackupFile)
	}
	if len(rep.PlannedAdditions) > 0 && rep.Action == "dry-run" {
		_, _ = fmt.Fprintf(w, "planned User PATH additions (%d):\n", len(rep.PlannedAdditions))
		for _, p := range rep.PlannedAdditions {
			_, _ = fmt.Fprintf(w, "  + %s\n", p)
		}
		_, _ = fmt.Fprintf(w, "planned User PATH value: %s\n", rep.UpdatedUserPath)
	}
	if len(rep.Added) > 0 {
		_, _ = fmt.Fprintf(w, "added to User PATH (HKCU\\Environment, REG_EXPAND_SZ) (%d):\n", len(rep.Added))
		for _, p := range rep.Added {
			_, _ = fmt.Fprintf(w, "  + %s\n", p)
		}
	}
	if rep.BroadcastAttempted {
		if rep.BroadcastError != "" {
			_, _ = fmt.Fprintf(w, "broadcast WM_SETTINGCHANGE: warning (%s)\n", rep.BroadcastError)
		} else {
			_, _ = fmt.Fprintf(w, "broadcast WM_SETTINGCHANGE: ok\n")
		}
	}
	if rep.Note != "" {
		_, _ = fmt.Fprintf(w, "note: %s\n", rep.Note)
	}
}

func formatListOrNone(items []string) string {
	if len(items) == 0 {
		return "none"
	}
	return strings.Join(items, ", ")
}
