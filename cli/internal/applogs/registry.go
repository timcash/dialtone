package applogs

import (
	"io/fs"
	"os"
	"path/filepath"
	"runtime"
	"sort"
	"strings"
	"time"
)

// OutputFormat controls how lines from a matched log file are formatted.
type OutputFormat int

const (
	FormatPlain OutputFormat = iota
	FormatClaudeJSONL
)

// PathRule defines one candidate log location for an app on a specific OS.
type PathRule struct {
	Template       string
	Recursive      bool
	Extensions     []string
	SkipSubdirs    []string
	TaskSubdirFile string
}

// AppSpec describes a known desktop app or CLI agent and its OS-specific log locations.
type AppSpec struct {
	Name                 string
	Aliases              []string
	Category             string
	Description          string
	Format               OutputFormat
	DarwinPaths          []PathRule
	WindowsPaths         []PathRule
	LinuxPaths           []PathRule
	DarwinInstalledDirs  []string
	WindowsInstalledDirs []string
	LinuxInstalledDirs   []string
}

// Env encapsulates host OS and user directory variables for deterministic path resolution.
type Env struct {
	GOOS         string
	HomeDir      string
	LocalAppData string
	AppData      string
}

// DefaultEnv builds an Env from the current host runtime and environment.
func DefaultEnv() Env {
	home, _ := os.UserHomeDir()
	localAppData := os.Getenv("LOCALAPPDATA")
	appData := os.Getenv("APPDATA")
	if runtime.GOOS == "windows" && home != "" {
		if localAppData == "" {
			localAppData = filepath.Join(home, "AppData", "Local")
		}
		if appData == "" {
			appData = filepath.Join(home, "AppData", "Roaming")
		}
	}
	return Env{
		GOOS:         runtime.GOOS,
		HomeDir:      home,
		LocalAppData: localAppData,
		AppData:      appData,
	}
}

var defaultExts = []string{".log", ".txt", ".jsonl", ".out", ".err"}
var logAndTxtExts = []string{".log", ".txt"}
var logOnlyExts = []string{".log"}
var jsonlOnlyExts = []string{".jsonl"}

// Apps is the authoritative app-to-path mapping table with separate macOS and Windows entries.
var Apps = []AppSpec{
	{
		Name:        "claude",
		Category:    "desktop",
		Description: "Claude desktop app",
		Format:      FormatPlain,
		DarwinPaths: []PathRule{
			{Template: "~/Library/Logs/Claude", Recursive: false, Extensions: logOnlyExts},
		},
		WindowsPaths: []PathRule{
			{Template: `%LOCALAPPDATA%\Claude\logs`, Recursive: false, Extensions: logOnlyExts},
			{Template: `%APPDATA%\Claude\logs`, Recursive: false, Extensions: logOnlyExts},
			{Template: `%LOCALAPPDATA%\Packages\Claude_*\LocalCache\Roaming\Claude\logs`, Recursive: false, Extensions: logOnlyExts},
		},
		DarwinInstalledDirs:  []string{"/Applications/Claude.app", "~/Library/Logs/Claude"},
		WindowsInstalledDirs: []string{`%LOCALAPPDATA%\Claude`, `%APPDATA%\Claude`, `%LOCALAPPDATA%\Packages\Claude_*`},
	},
	{
		Name:        "antigravity",
		Category:    "desktop",
		Description: "Antigravity desktop app",
		Format:      FormatPlain,
		DarwinPaths: []PathRule{
			{Template: "~/Library/Logs/Antigravity", Recursive: false, Extensions: logOnlyExts},
		},
		WindowsPaths: []PathRule{
			{Template: `%APPDATA%\Antigravity\logs`, Recursive: false, Extensions: logOnlyExts},
			{Template: `%LOCALAPPDATA%\Antigravity\logs`, Recursive: false, Extensions: logOnlyExts},
		},
		DarwinInstalledDirs:  []string{"/Applications/Antigravity.app", "~/Library/Logs/Antigravity"},
		WindowsInstalledDirs: []string{`%APPDATA%\Antigravity`, `%LOCALAPPDATA%\Antigravity`},
	},
	{
		Name:        "chatgpt",
		Aliases:     []string{"codex"},
		Category:    "desktop",
		Description: "ChatGPT / Codex desktop app",
		Format:      FormatPlain,
		DarwinPaths: []PathRule{
			{Template: "~/Library/Logs/com.openai.codex", Recursive: true, Extensions: logOnlyExts},
		},
		WindowsPaths: []PathRule{
			{Template: `%LOCALAPPDATA%\OpenAI`, Recursive: true, Extensions: logOnlyExts},
			{Template: `%APPDATA%\OpenAI`, Recursive: true, Extensions: logOnlyExts},
			{Template: `%APPDATA%\Codex`, Recursive: true, Extensions: logOnlyExts},
			{Template: `%LOCALAPPDATA%\Packages\OpenAI.Codex_*\LocalCache\Local\Codex\Logs`, Recursive: true, Extensions: logOnlyExts},
			{Template: `%LOCALAPPDATA%\Packages\OpenAI.Codex_*\LocalCache\Roaming\Codex\Logs`, Recursive: true, Extensions: logOnlyExts},
		},
		DarwinInstalledDirs:  []string{"/Applications/ChatGPT.app", "~/Library/Logs/com.openai.codex"},
		WindowsInstalledDirs: []string{`%LOCALAPPDATA%\OpenAI`, `%APPDATA%\OpenAI`, `%APPDATA%\Codex`, `%LOCALAPPDATA%\Packages\OpenAI.Codex_*`},
	},
	{
		Name:        "grok-bot",
		Category:    "desktop",
		Description: "Grok Bot desktop app",
		Format:      FormatPlain,
		DarwinPaths: []PathRule{
			{Template: "~/Library/Logs/Grok Bot", Recursive: false, Extensions: logOnlyExts},
			{Template: "~/Library/Application Support/Grok Bot/logs", Recursive: false, Extensions: logOnlyExts},
			{Template: "~/Library/Application Support/grok-bot-computer-use", Recursive: false, Extensions: logOnlyExts},
		},
		WindowsPaths: []PathRule{
			{Template: `%APPDATA%\Grok Bot\logs`, Recursive: false, Extensions: logOnlyExts},
			{Template: `%LOCALAPPDATA%\Grok Bot\logs`, Recursive: false, Extensions: logOnlyExts},
		},
		DarwinInstalledDirs:  []string{"/Applications/Grok Bot.app", "~/Library/Application Support/Grok Bot", "~/Library/Application Support/grok-bot-computer-use"},
		WindowsInstalledDirs: []string{`%APPDATA%\Grok Bot`, `%LOCALAPPDATA%\Grok Bot`},
	},
	{
		Name:        "claude-code",
		Category:    "cli",
		Description: "Claude Code CLI transcripts and debug logs",
		Format:      FormatClaudeJSONL,
		DarwinPaths: []PathRule{
			{Template: "~/.claude/projects", Recursive: true, Extensions: jsonlOnlyExts, SkipSubdirs: []string{"subagents"}},
			{Template: "~/.claude/debug", Recursive: true, Extensions: defaultExts},
		},
		WindowsPaths: []PathRule{
			{Template: `%USERPROFILE%\.claude\projects`, Recursive: true, Extensions: jsonlOnlyExts, SkipSubdirs: []string{"subagents"}},
			{Template: `%USERPROFILE%\.claude\debug`, Recursive: true, Extensions: defaultExts},
		},
		LinuxPaths: []PathRule{
			{Template: "~/.claude/projects", Recursive: true, Extensions: jsonlOnlyExts, SkipSubdirs: []string{"subagents"}},
			{Template: "~/.claude/debug", Recursive: true, Extensions: defaultExts},
		},
		DarwinInstalledDirs:  []string{"~/.claude"},
		WindowsInstalledDirs: []string{`%USERPROFILE%\.claude`},
		LinuxInstalledDirs:   []string{"~/.claude"},
	},
	{
		Name:        "codex-cli",
		Category:    "cli",
		Description: "Codex CLI logs",
		Format:      FormatPlain,
		DarwinPaths: []PathRule{
			{Template: "~/.codex/log", Recursive: false, Extensions: logOnlyExts},
		},
		WindowsPaths: []PathRule{
			{Template: `%USERPROFILE%\.codex\log`, Recursive: false, Extensions: logOnlyExts},
		},
		LinuxPaths: []PathRule{
			{Template: "~/.codex/log", Recursive: false, Extensions: logOnlyExts},
		},
		DarwinInstalledDirs:  []string{"~/.codex/log"},
		WindowsInstalledDirs: []string{`%USERPROFILE%\.codex\log`},
		LinuxInstalledDirs:   []string{"~/.codex/log"},
	},
	{
		Name:        "agy",
		Aliases:     []string{"antigravity-cli"},
		Category:    "cli",
		Description: "Antigravity CLI logs",
		Format:      FormatPlain,
		DarwinPaths: []PathRule{
			{Template: "~/.gemini/antigravity-cli/log", Recursive: false, Extensions: logAndTxtExts},
			{Template: "~/.gemini/antigravity-cli", Recursive: false, Extensions: logAndTxtExts},
		},
		WindowsPaths: []PathRule{
			{Template: `%USERPROFILE%\.gemini\antigravity-cli\log`, Recursive: false, Extensions: logAndTxtExts},
			{Template: `%USERPROFILE%\.gemini\antigravity-cli`, Recursive: false, Extensions: logAndTxtExts},
		},
		LinuxPaths: []PathRule{
			{Template: "~/.gemini/antigravity-cli/log", Recursive: false, Extensions: logAndTxtExts},
			{Template: "~/.gemini/antigravity-cli", Recursive: false, Extensions: logAndTxtExts},
		},
		DarwinInstalledDirs:  []string{"~/.gemini/antigravity-cli"},
		WindowsInstalledDirs: []string{`%USERPROFILE%\.gemini\antigravity-cli`},
		LinuxInstalledDirs:   []string{"~/.gemini/antigravity-cli"},
	},
	{
		Name:        "gemini-cli",
		Category:    "cli",
		Description: "Gemini CLI logs",
		Format:      FormatPlain,
		DarwinPaths: []PathRule{
			{Template: "~/.gemini/logs", Recursive: true, Extensions: defaultExts},
			{Template: "~/.gemini/log", Recursive: true, Extensions: defaultExts},
		},
		WindowsPaths: []PathRule{
			{Template: `%USERPROFILE%\.gemini\logs`, Recursive: true, Extensions: defaultExts},
			{Template: `%USERPROFILE%\.gemini\log`, Recursive: true, Extensions: defaultExts},
		},
		LinuxPaths: []PathRule{
			{Template: "~/.gemini/logs", Recursive: true, Extensions: defaultExts},
			{Template: "~/.gemini/log", Recursive: true, Extensions: defaultExts},
		},
		DarwinInstalledDirs:  []string{"~/.gemini/logs", "~/.gemini/log"},
		WindowsInstalledDirs: []string{`%USERPROFILE%\.gemini\logs`, `%USERPROFILE%\.gemini\log`},
		LinuxInstalledDirs:   []string{"~/.gemini/logs", "~/.gemini/log"},
	},
	{
		Name:        "dialtone-agent",
		Category:    "cli",
		Description: "Dialtone agent worker and task-run logs",
		Format:      FormatPlain,
		DarwinPaths: []PathRule{
			{Template: "~/.dialtone/plugins/agent", Recursive: false, Extensions: logOnlyExts},
			{Template: "~/.dialtone/plugins/agent/logs", Recursive: false, Extensions: logOnlyExts, TaskSubdirFile: "combined.log"},
		},
		WindowsPaths: []PathRule{
			{Template: `%USERPROFILE%\.dialtone\plugins\agent`, Recursive: false, Extensions: logOnlyExts},
			{Template: `%USERPROFILE%\.dialtone\plugins\agent\logs`, Recursive: false, Extensions: logOnlyExts, TaskSubdirFile: "combined.log"},
		},
		LinuxPaths: []PathRule{
			{Template: "~/.dialtone/plugins/agent", Recursive: false, Extensions: logOnlyExts},
			{Template: "~/.dialtone/plugins/agent/logs", Recursive: false, Extensions: logOnlyExts, TaskSubdirFile: "combined.log"},
		},
		DarwinInstalledDirs:  []string{"~/.dialtone/plugins/agent"},
		WindowsInstalledDirs: []string{`%USERPROFILE%\.dialtone\plugins\agent`},
		LinuxInstalledDirs:   []string{"~/.dialtone/plugins/agent"},
	},
	{
		Name:        "dialtone-task",
		Category:    "cli",
		Description: "Dialtone task server logs (deprecated Dec 6 2026; retained for reading historical logs)",
		Format:      FormatPlain,
		DarwinPaths: []PathRule{
			{Template: "~/.dialtone/plugins/task", Recursive: false, Extensions: logOnlyExts},
		},
		WindowsPaths: []PathRule{
			{Template: `%USERPROFILE%\.dialtone\plugins\task`, Recursive: false, Extensions: logOnlyExts},
		},
		LinuxPaths: []PathRule{
			{Template: "~/.dialtone/plugins/task", Recursive: false, Extensions: logOnlyExts},
		},
		DarwinInstalledDirs:  []string{"~/.dialtone/plugins/task"},
		WindowsInstalledDirs: []string{`%USERPROFILE%\.dialtone\plugins\task`},
		LinuxInstalledDirs:   []string{"~/.dialtone/plugins/task"},
	},
	{
		Name:        "dialtone-node",
		Category:    "cli",
		Description: "Dialtone node background daemon logs",
		Format:      FormatPlain,
		DarwinPaths: []PathRule{
			{Template: "~/.dialtone", Recursive: false, Extensions: logOnlyExts},
		},
		WindowsPaths: []PathRule{
			{Template: `%USERPROFILE%\.dialtone`, Recursive: false, Extensions: logOnlyExts},
		},
		LinuxPaths: []PathRule{
			{Template: "~/.dialtone", Recursive: false, Extensions: logOnlyExts},
		},
		DarwinInstalledDirs:  []string{"~/.dialtone"},
		WindowsInstalledDirs: []string{`%USERPROFILE%\.dialtone`},
		LinuxInstalledDirs:   []string{"~/.dialtone"},
	},
	{
		Name:        "adb",
		Aliases:     []string{"logcat"},
		Category:    "cli",
		Description: "Android / Quest adb logcat capture logs",
		Format:      FormatPlain,
		DarwinPaths: []PathRule{
			{Template: "~/agy-jobs/*/logcat*.txt", Recursive: false, Extensions: logAndTxtExts},
			{Template: "~/agy-jobs/*/logcat*.log", Recursive: false, Extensions: logAndTxtExts},
			{Template: "~/agy-jobs/*/adb*.txt", Recursive: false, Extensions: logAndTxtExts},
			{Template: "~/agy-jobs/*/adb*.log", Recursive: false, Extensions: logAndTxtExts},
			{Template: "~/agy-jobs/*/logs/logcat*.txt", Recursive: false, Extensions: logAndTxtExts},
			{Template: "~/agy-jobs/*/logs/logcat*.log", Recursive: false, Extensions: logAndTxtExts},
			{Template: "~/.dialtone/logs/adb", Recursive: false, Extensions: logAndTxtExts},
		},
		WindowsPaths: []PathRule{
			{Template: `%USERPROFILE%\agy-jobs\*\logcat*.txt`, Recursive: false, Extensions: logAndTxtExts},
			{Template: `%USERPROFILE%\agy-jobs\*\logcat*.log`, Recursive: false, Extensions: logAndTxtExts},
			{Template: `%USERPROFILE%\agy-jobs\*\adb*.txt`, Recursive: false, Extensions: logAndTxtExts},
			{Template: `%USERPROFILE%\agy-jobs\*\adb*.log`, Recursive: false, Extensions: logAndTxtExts},
			{Template: `%USERPROFILE%\agy-jobs\*\logs\logcat*.txt`, Recursive: false, Extensions: logAndTxtExts},
			{Template: `%USERPROFILE%\agy-jobs\*\logs\logcat*.log`, Recursive: false, Extensions: logAndTxtExts},
			{Template: `%USERPROFILE%\.dialtone\logs\adb`, Recursive: false, Extensions: logAndTxtExts},
		},
		LinuxPaths: []PathRule{
			{Template: "~/agy-jobs/*/logcat*.txt", Recursive: false, Extensions: logAndTxtExts},
			{Template: "~/agy-jobs/*/logcat*.log", Recursive: false, Extensions: logAndTxtExts},
			{Template: "~/agy-jobs/*/adb*.txt", Recursive: false, Extensions: logAndTxtExts},
			{Template: "~/agy-jobs/*/adb*.log", Recursive: false, Extensions: logAndTxtExts},
			{Template: "~/agy-jobs/*/logs/logcat*.txt", Recursive: false, Extensions: logAndTxtExts},
			{Template: "~/agy-jobs/*/logs/logcat*.log", Recursive: false, Extensions: logAndTxtExts},
			{Template: "~/.dialtone/logs/adb", Recursive: false, Extensions: logAndTxtExts},
		},
		DarwinInstalledDirs:  []string{"~/agy-jobs/*/logcat*.txt", "~/agy-jobs/*/logcat*.log", "~/agy-jobs/*/adb*.txt", "~/agy-jobs/*/adb*.log", "~/.dialtone/logs/adb"},
		WindowsInstalledDirs: []string{`%USERPROFILE%\agy-jobs\*\logcat*.txt`, `%USERPROFILE%\agy-jobs\*\logcat*.log`, `%USERPROFILE%\agy-jobs\*\adb*.txt`, `%USERPROFILE%\agy-jobs\*\adb*.log`, `%USERPROFILE%\.dialtone\logs\adb`},
		LinuxInstalledDirs:   []string{"~/agy-jobs/*/logcat*.txt", "~/agy-jobs/*/logcat*.log", "~/agy-jobs/*/adb*.txt", "~/agy-jobs/*/adb*.log", "~/.dialtone/logs/adb"},
	},
	{
		Name:        "sim-serve",
		Category:    "cli",
		Description: "metaquest-robot sim-serve stdout/stderr logs",
		Format:      FormatPlain,
		DarwinPaths: []PathRule{
			{Template: "~/agy-jobs/*/sim-serve*.log", Recursive: false, Extensions: logAndTxtExts},
			{Template: "~/agy-jobs/*/sim-serve*.txt", Recursive: false, Extensions: logAndTxtExts},
			{Template: "~/agy-jobs/*/logs/sim-serve*.log", Recursive: false, Extensions: logAndTxtExts},
			{Template: "~/.dialtone/logs/sim-serve", Recursive: false, Extensions: logAndTxtExts},
		},
		WindowsPaths: []PathRule{
			{Template: `%USERPROFILE%\agy-jobs\*\sim-serve*.log`, Recursive: false, Extensions: logAndTxtExts},
			{Template: `%USERPROFILE%\agy-jobs\*\sim-serve*.txt`, Recursive: false, Extensions: logAndTxtExts},
			{Template: `%USERPROFILE%\agy-jobs\*\logs\sim-serve*.log`, Recursive: false, Extensions: logAndTxtExts},
			{Template: `%USERPROFILE%\.dialtone\logs\sim-serve`, Recursive: false, Extensions: logAndTxtExts},
		},
		LinuxPaths: []PathRule{
			{Template: "~/agy-jobs/*/sim-serve*.log", Recursive: false, Extensions: logAndTxtExts},
			{Template: "~/agy-jobs/*/sim-serve*.txt", Recursive: false, Extensions: logAndTxtExts},
			{Template: "~/agy-jobs/*/logs/sim-serve*.log", Recursive: false, Extensions: logAndTxtExts},
			{Template: "~/.dialtone/logs/sim-serve", Recursive: false, Extensions: logAndTxtExts},
		},
		DarwinInstalledDirs:  []string{"~/agy-jobs/*/sim-serve*.log", "~/agy-jobs/*/sim-serve*.txt", "~/.dialtone/logs/sim-serve"},
		WindowsInstalledDirs: []string{`%USERPROFILE%\agy-jobs\*\sim-serve*.log`, `%USERPROFILE%\agy-jobs\*\sim-serve*.txt`, `%USERPROFILE%\.dialtone\logs\sim-serve`},
		LinuxInstalledDirs:   []string{"~/agy-jobs/*/sim-serve*.log", "~/agy-jobs/*/sim-serve*.txt", "~/.dialtone/logs/sim-serve"},
	},
	{
		Name:        "metaquest-robot",
		Category:    "cli",
		Description: "metaquest-robot per-run logs",
		Format:      FormatPlain,
		DarwinPaths: []PathRule{
			{Template: "~/agy-jobs/*/metaquest-robot/logs", Recursive: true, Extensions: logAndTxtExts},
			{Template: "~/metaquest-robot/logs", Recursive: true, Extensions: logAndTxtExts},
		},
		WindowsPaths: []PathRule{
			{Template: `%USERPROFILE%\agy-jobs\*\metaquest-robot\logs`, Recursive: true, Extensions: logAndTxtExts},
			{Template: `%USERPROFILE%\metaquest-robot\logs`, Recursive: true, Extensions: logAndTxtExts},
			{Template: `%LOCALAPPDATA%\metaquest-robot\logs`, Recursive: true, Extensions: logAndTxtExts},
		},
		LinuxPaths: []PathRule{
			{Template: "~/agy-jobs/*/metaquest-robot/logs", Recursive: true, Extensions: logAndTxtExts},
			{Template: "~/metaquest-robot/logs", Recursive: true, Extensions: logAndTxtExts},
			{Template: "~/.local/share/metaquest-robot/logs", Recursive: true, Extensions: logAndTxtExts},
		},
		DarwinInstalledDirs:  []string{"~/agy-jobs/*/metaquest-robot", "~/metaquest-robot"},
		WindowsInstalledDirs: []string{`%USERPROFILE%\agy-jobs\*\metaquest-robot`, `%USERPROFILE%\metaquest-robot`, `%LOCALAPPDATA%\metaquest-robot`},
		LinuxInstalledDirs:   []string{"~/agy-jobs/*/metaquest-robot", "~/metaquest-robot", "~/.local/share/metaquest-robot"},
	},
}

// ResolveApp looks up an AppSpec by canonical name or alias (case-insensitive).
func ResolveApp(name string) (*AppSpec, bool) {
	needle := strings.ToLower(strings.TrimSpace(name))
	for i := range Apps {
		if Apps[i].Name == needle {
			return &Apps[i], true
		}
		for _, alias := range Apps[i].Aliases {
			if alias == needle {
				return &Apps[i], true
			}
		}
	}
	return nil, false
}

// ValidAppNames returns all canonical app names.
func ValidAppNames() []string {
	out := make([]string, 0, len(Apps))
	for _, a := range Apps {
		out = append(out, a.Name)
	}
	return out
}

// ValidAppAliases returns human-readable "alias -> canonical" entries for all registered aliases.
func ValidAppAliases() []string {
	var out []string
	for _, a := range Apps {
		for _, alias := range a.Aliases {
			out = append(out, alias+" -> "+a.Name)
		}
	}
	return out
}

// PathRulesForOS returns the PathRule list for the given OS.
func (a *AppSpec) PathRulesForOS(goos string) []PathRule {
	switch strings.ToLower(goos) {
	case "windows":
		return a.WindowsPaths
	case "darwin":
		return a.DarwinPaths
	default:
		if len(a.LinuxPaths) > 0 {
			return a.LinuxPaths
		}
		return a.DarwinPaths
	}
}

func (a *AppSpec) installedDirsForOS(goos string) []string {
	switch strings.ToLower(goos) {
	case "windows":
		return a.WindowsInstalledDirs
	case "darwin":
		return a.DarwinInstalledDirs
	default:
		if len(a.LinuxInstalledDirs) > 0 {
			return a.LinuxInstalledDirs
		}
		return a.DarwinInstalledDirs
	}
}

// ExpandTemplate expands ~, %USERPROFILE%, %LOCALAPPDATA%, %APPDATA%, and glob wildcards.
// If a glob produces no matches on disk, the literal expanded template is returned so
// --list still displays the candidate path.
func ExpandTemplate(env Env, tmpl string) []string {
	p := tmpl
	if strings.HasPrefix(p, "~/") || p == "~" {
		p = env.HomeDir + strings.TrimPrefix(p, "~")
	}
	p = strings.ReplaceAll(p, "%USERPROFILE%", env.HomeDir)
	p = strings.ReplaceAll(p, "%LOCALAPPDATA%", env.LocalAppData)
	p = strings.ReplaceAll(p, "%APPDATA%", env.AppData)

	// Convert separators to current host OS for filesystem access.
	p = filepath.FromSlash(strings.ReplaceAll(p, "\\", "/"))

	if strings.ContainsAny(p, "*?[") {
		matches, err := filepath.Glob(p)
		if err == nil && len(matches) > 0 {
			sort.Strings(matches)
			return matches
		}
	}
	return []string{p}
}

// ResolvedCandidatePaths returns the deduplicated list of resolved candidate directories for an app.
func ResolvedCandidatePaths(env Env, spec *AppSpec) []string {
	seen := map[string]bool{}
	var out []string
	for _, rule := range spec.PathRulesForOS(env.GOOS) {
		for _, expanded := range ExpandTemplate(env, rule.Template) {
			if !seen[expanded] {
				seen[expanded] = true
				out = append(out, expanded)
			}
		}
	}
	return out
}

// IsAppInstalled checks whether any known install directory or candidate log directory exists.
func IsAppInstalled(env Env, spec *AppSpec) bool {
	for _, tmpl := range spec.installedDirsForOS(env.GOOS) {
		for _, p := range ExpandTemplate(env, tmpl) {
			if strings.ContainsAny(p, "*?[") {
				continue
			}
			if _, err := os.Stat(p); err == nil {
				return true
			}
		}
	}
	return false
}

type logCandidate struct {
	path    string
	modTime time.Time
}

func ruleAllowsExt(rule PathRule, name string) bool {
	if !HasAllowedExtension(name) {
		return false
	}
	if len(rule.Extensions) == 0 {
		return true
	}
	ext := strings.ToLower(filepath.Ext(name))
	for _, allowed := range rule.Extensions {
		if ext == strings.ToLower(allowed) {
			return true
		}
	}
	return false
}

func shouldSkipSubdir(rule PathRule, dirName string, includeSkipped bool) bool {
	if IsBlockedDirName(dirName) {
		return true
	}
	if includeSkipped {
		return false
	}
	lower := strings.ToLower(dirName)
	for _, s := range rule.SkipSubdirs {
		if lower == strings.ToLower(s) {
			return true
		}
	}
	return false
}

// DiscoverLogs enumerates all safe log files matching the app's rules, sorted newest first.
// It never opens or reads any file contents.
func DiscoverLogs(env Env, spec *AppSpec, includeSkippedSubdirs bool) []logCandidate {
	seen := map[string]bool{}
	var results []logCandidate

	addFile := func(fullPath string, info os.FileInfo, rule PathRule) {
		if info == nil || info.IsDir() {
			return
		}
		if !ruleAllowsExt(rule, info.Name()) {
			return
		}
		if !IsPathSafe(fullPath) {
			return
		}
		if seen[fullPath] {
			return
		}
		seen[fullPath] = true
		results = append(results, logCandidate{
			path:    fullPath,
			modTime: info.ModTime(),
		})
	}

	for _, rule := range spec.PathRulesForOS(env.GOOS) {
		for _, dir := range ExpandTemplate(env, rule.Template) {
			if strings.ContainsAny(dir, "*?[") {
				continue
			}
			stat, err := os.Stat(dir)
			if err != nil {
				continue
			}
			if !stat.IsDir() {
				addFile(dir, stat, rule)
				continue
			}

			if rule.TaskSubdirFile != "" {
				entries, err := os.ReadDir(dir)
				if err != nil {
					continue
				}
				for _, entry := range entries {
					if !entry.IsDir() || IsBlockedDirName(entry.Name()) {
						continue
					}
					target := filepath.Join(dir, entry.Name(), rule.TaskSubdirFile)
					if info, err := os.Stat(target); err == nil && !info.IsDir() {
						addFile(target, info, rule)
					}
				}
				continue
			}

			if !rule.Recursive {
				entries, err := os.ReadDir(dir)
				if err != nil {
					continue
				}
				for _, entry := range entries {
					if entry.IsDir() {
						continue
					}
					info, err := entry.Info()
					if err != nil {
						continue
					}
					addFile(filepath.Join(dir, entry.Name()), info, rule)
				}
				continue
			}

			_ = filepath.WalkDir(dir, func(p string, d fs.DirEntry, walkErr error) error {
				if walkErr != nil {
					return nil
				}
				if d.IsDir() {
					if p != dir && shouldSkipSubdir(rule, d.Name(), includeSkippedSubdirs) {
						return filepath.SkipDir
					}
					return nil
				}
				info, err := d.Info()
				if err != nil {
					return nil
				}
				addFile(p, info, rule)
				return nil
			})
		}
	}

	sort.Slice(results, func(i, j int) bool {
		if !results[i].modTime.Equal(results[j].modTime) {
			return results[i].modTime.After(results[j].modTime)
		}
		return results[i].path < results[j].path
	})
	return results
}

// FindNewestLog returns the path of the newest safe log file for spec, or "" if none exist.
func FindNewestLog(env Env, spec *AppSpec) (string, error) {
	candidates := DiscoverLogs(env, spec, false)
	if len(candidates) == 0 {
		return "", nil
	}
	return candidates[0].path, nil
}

// FindSpecificLog resolves a --file argument within the app's candidate locations.
// For dialtone-agent, fileName may also be a task ID matching logs/<task-id>/combined.log.
func FindSpecificLog(env Env, spec *AppSpec, fileName string) (string, error) {
	if err := ValidateFileFlag(fileName); err != nil {
		return "", err
	}

	// Special case: dialtone-agent --file <task-id> -> logs/<task-id>/combined.log
	// (falling back to stdout.log / stderr.log for in-progress tasks).
	for _, rule := range spec.PathRulesForOS(env.GOOS) {
		if rule.TaskSubdirFile == "" {
			continue
		}
		for _, dir := range ExpandTemplate(env, rule.Template) {
			if strings.ContainsAny(dir, "*?[") {
				continue
			}
			for _, candidateName := range []string{rule.TaskSubdirFile, "stdout.log", "stderr.log"} {
				target := filepath.Join(dir, fileName, candidateName)
				if info, err := os.Stat(target); err == nil && !info.IsDir() && IsPathSafe(target) {
					return target, nil
				}
			}
		}
	}

	// General lookup across all discovered logs (including subagents for claude-code when --file is given).
	candidates := DiscoverLogs(env, spec, true)
	for _, c := range candidates {
		base := filepath.Base(c.path)
		if strings.EqualFold(base, fileName) {
			return c.path, nil
		}
	}
	return "", nil
}
