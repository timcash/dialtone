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

// AppSpec describes a known desktop app, CLI agent, or OS log source and its OS-specific locations.
type AppSpec struct {
	Name                 string
	Aliases              []string
	Category             string
	Description          string
	Format               OutputFormat
	EnvVars              []string
	Binaries             []string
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
	FromHost     bool
	EnvMap       map[string]string
}

// LookupEnv returns an environment variable from EnvMap if set (for hermetic tests),
// falling back to os.Getenv only when Env was created from the live host via DefaultEnv().
func (e Env) LookupEnv(key string) string {
	if e.EnvMap != nil {
		return e.EnvMap[key]
	}
	if e.FromHost {
		return os.Getenv(key)
	}
	return ""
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
		FromHost:     true,
	}
}

var defaultExts = []string{".log", ".txt", ".jsonl", ".out", ".err"}
var logAndTxtExts = []string{".log", ".txt"}
var logOutErrExts = []string{".log", ".out", ".err"}
var logOnlyExts = []string{".log"}
var jsonlOnlyExts = []string{".jsonl"}

// Apps is the authoritative app-to-path mapping table with separate macOS and Windows entries.
var Apps = []AppSpec{
	{
		Name:        "claude",
		Category:    "desktop",
		Description: "Claude desktop app",
		Format:      FormatPlain,
		EnvVars:     []string{"CLAUDE_DESKTOP_HOME"},
		DarwinPaths: []PathRule{
			{Template: "~/Library/Logs/Claude", Recursive: false, Extensions: logOnlyExts},
		},
		WindowsPaths: []PathRule{
			{Template: `%LOCALAPPDATA%\Claude\logs`, Recursive: false, Extensions: logOnlyExts},
			{Template: `%APPDATA%\Claude\logs`, Recursive: false, Extensions: logOnlyExts},
			{Template: `%LOCALAPPDATA%\Packages\Claude_*\LocalCache\Roaming\Claude\logs`, Recursive: false, Extensions: logOnlyExts},
		},
		LinuxPaths: []PathRule{
			{Template: "~/.config/Claude/logs", Recursive: true, Extensions: logOnlyExts},
			{Template: "~/.local/share/Claude/logs", Recursive: true, Extensions: logOnlyExts},
		},
		DarwinInstalledDirs:  []string{"/Applications/Claude.app", "~/Library/Logs/Claude"},
		WindowsInstalledDirs: []string{`%LOCALAPPDATA%\Claude`, `%APPDATA%\Claude`, `%LOCALAPPDATA%\Packages\Claude_*`},
		LinuxInstalledDirs:   []string{"~/.config/Claude", "~/.local/share/Claude"},
	},
	{
		Name:        "antigravity",
		Category:    "desktop",
		Description: "Antigravity desktop app",
		Format:      FormatPlain,
		EnvVars:     []string{"ANTIGRAVITY_HOME"},
		DarwinPaths: []PathRule{
			{Template: "~/Library/Logs/Antigravity", Recursive: true, Extensions: logOnlyExts},
		},
		WindowsPaths: []PathRule{
			{Template: `%APPDATA%\Antigravity\logs`, Recursive: true, Extensions: logOnlyExts},
			{Template: `%LOCALAPPDATA%\Antigravity\logs`, Recursive: true, Extensions: logOnlyExts},
		},
		LinuxPaths: []PathRule{
			{Template: "~/.config/Antigravity/logs", Recursive: true, Extensions: logOnlyExts},
			{Template: "~/.local/share/Antigravity/logs", Recursive: true, Extensions: logOnlyExts},
		},
		DarwinInstalledDirs:  []string{"/Applications/Antigravity.app", "~/Library/Logs/Antigravity"},
		WindowsInstalledDirs: []string{`%APPDATA%\Antigravity`, `%LOCALAPPDATA%\Antigravity`},
		LinuxInstalledDirs:   []string{"~/.config/Antigravity", "~/.local/share/Antigravity"},
	},
	{
		Name:        "chatgpt",
		Aliases:     []string{"codex", "codex-desktop"},
		Category:    "desktop",
		Description: "ChatGPT / Codex desktop app",
		Format:      FormatPlain,
		EnvVars:     []string{"CHATGPT_HOME", "OPENAI_DESKTOP_HOME"},
		DarwinPaths: []PathRule{
			{Template: "~/Library/Logs/com.openai.codex", Recursive: true, Extensions: logOnlyExts},
			{Template: "~/Library/Logs/ChatGPT", Recursive: true, Extensions: logOnlyExts},
			{Template: "~/Library/Logs/OpenAI", Recursive: true, Extensions: logOnlyExts},
			{Template: "~/Library/Application Support/com.openai.chat/logs", Recursive: true, Extensions: logOnlyExts},
		},
		WindowsPaths: []PathRule{
			{Template: `%LOCALAPPDATA%\OpenAI`, Recursive: true, Extensions: logOnlyExts},
			{Template: `%APPDATA%\OpenAI`, Recursive: true, Extensions: logOnlyExts},
			{Template: `%LOCALAPPDATA%\ChatGPT\logs`, Recursive: true, Extensions: logOnlyExts},
			{Template: `%APPDATA%\ChatGPT\logs`, Recursive: true, Extensions: logOnlyExts},
			{Template: `%APPDATA%\Codex`, Recursive: true, Extensions: logOnlyExts},
			{Template: `%LOCALAPPDATA%\Packages\OpenAI.Codex_*\LocalCache\Local\Codex\Logs`, Recursive: true, Extensions: logOnlyExts},
			{Template: `%LOCALAPPDATA%\Packages\OpenAI.Codex_*\LocalCache\Roaming\Codex\Logs`, Recursive: true, Extensions: logOnlyExts},
		},
		LinuxPaths: []PathRule{
			{Template: "~/.config/ChatGPT/logs", Recursive: true, Extensions: logOnlyExts},
			{Template: "~/.config/Codex/logs", Recursive: true, Extensions: logOnlyExts},
			{Template: "~/.local/share/Codex/logs", Recursive: true, Extensions: logOnlyExts},
		},
		DarwinInstalledDirs:  []string{"/Applications/ChatGPT.app", "~/Library/Logs/com.openai.codex", "~/Library/Logs/ChatGPT"},
		WindowsInstalledDirs: []string{`%LOCALAPPDATA%\OpenAI`, `%APPDATA%\OpenAI`, `%LOCALAPPDATA%\ChatGPT`, `%APPDATA%\Codex`, `%LOCALAPPDATA%\Packages\OpenAI.Codex_*`},
		LinuxInstalledDirs:   []string{"~/.config/ChatGPT", "~/.config/Codex", "~/.local/share/Codex"},
	},
	{
		Name:        "grok-bot",
		Category:    "desktop",
		Description: "Grok Bot desktop app and daemon",
		Format:      FormatPlain,
		EnvVars:     []string{"GROK_BOT_HOME", "GROKBOT_HOME"},
		DarwinPaths: []PathRule{
			{Template: "~/Library/Logs/Grok Bot", Recursive: false, Extensions: logOnlyExts},
			{Template: "~/Library/Application Support/Grok Bot/logs", Recursive: false, Extensions: logOnlyExts},
			{Template: "~/Library/Application Support/grok-bot-computer-use", Recursive: false, Extensions: logOnlyExts},
			{Template: "~/.grokbot", Recursive: true, Extensions: defaultExts},
		},
		WindowsPaths: []PathRule{
			{Template: `%APPDATA%\Grok Bot\logs`, Recursive: false, Extensions: logOnlyExts},
			{Template: `%LOCALAPPDATA%\Grok Bot\logs`, Recursive: false, Extensions: logOnlyExts},
			{Template: `%USERPROFILE%\.grokbot`, Recursive: true, Extensions: defaultExts},
		},
		LinuxPaths: []PathRule{
			{Template: "~/.grokbot", Recursive: true, Extensions: defaultExts},
			{Template: "~/.config/Grok Bot/logs", Recursive: true, Extensions: defaultExts},
			{Template: "~/.local/share/grok-bot/logs", Recursive: true, Extensions: defaultExts},
		},
		DarwinInstalledDirs:  []string{"/Applications/Grok Bot.app", "~/Library/Application Support/Grok Bot", "~/Library/Application Support/grok-bot-computer-use", "~/.grokbot"},
		WindowsInstalledDirs: []string{`%APPDATA%\Grok Bot`, `%LOCALAPPDATA%\Grok Bot`, `%USERPROFILE%\.grokbot`},
		LinuxInstalledDirs:   []string{"~/.grokbot", "~/.config/Grok Bot", "~/.local/share/grok-bot"},
	},
	{
		Name:        "grok-cli",
		Aliases:     []string{"grok-build", "grok", "grok-code"},
		Category:    "cli",
		Description: "Grok / grok-build CLI unified and session logs",
		Format:      FormatPlain,
		EnvVars:     []string{"GROK_HOME", "GROK_CONFIG_DIR", "GROK_BUILD_HOME"},
		Binaries:    []string{"grok", "grok-build"},
		DarwinPaths: []PathRule{
			{Template: "~/.grok/logs", Recursive: true, Extensions: defaultExts},
			{Template: "~/.grok/sessions", Recursive: true, Extensions: defaultExts},
			{Template: "~/.config/grok/logs", Recursive: true, Extensions: defaultExts},
		},
		WindowsPaths: []PathRule{
			{Template: `%USERPROFILE%\.grok\logs`, Recursive: true, Extensions: defaultExts},
			{Template: `%USERPROFILE%\.grok\sessions`, Recursive: true, Extensions: defaultExts},
			{Template: `%LOCALAPPDATA%\grok\logs`, Recursive: true, Extensions: defaultExts},
			{Template: `%APPDATA%\grok\logs`, Recursive: true, Extensions: defaultExts},
		},
		LinuxPaths: []PathRule{
			{Template: "~/.grok/logs", Recursive: true, Extensions: defaultExts},
			{Template: "~/.grok/sessions", Recursive: true, Extensions: defaultExts},
			{Template: "~/.config/grok/logs", Recursive: true, Extensions: defaultExts},
			{Template: "~/.local/share/grok/logs", Recursive: true, Extensions: defaultExts},
		},
		DarwinInstalledDirs:  []string{"~/.grok", "~/.config/grok"},
		WindowsInstalledDirs: []string{`%USERPROFILE%\.grok`, `%LOCALAPPDATA%\grok`, `%APPDATA%\grok`},
		LinuxInstalledDirs:   []string{"~/.grok", "~/.config/grok", "~/.local/share/grok"},
	},
	{
		Name:        "claude-code",
		Aliases:     []string{"claude-cli"},
		Category:    "cli",
		Description: "Claude Code CLI transcripts and debug logs",
		Format:      FormatClaudeJSONL,
		EnvVars:     []string{"CLAUDE_CONFIG_DIR"},
		Binaries:    []string{"claude"},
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
		Description: "Codex CLI logs and session transcripts",
		Format:      FormatPlain,
		EnvVars:     []string{"CODEX_HOME"},
		Binaries:    []string{"codex"},
		DarwinPaths: []PathRule{
			{Template: "~/.codex/log", Recursive: false, Extensions: logOnlyExts},
			{Template: "~/.codex/sessions", Recursive: true, Extensions: defaultExts},
			{Template: "~/.codex/archived_sessions", Recursive: true, Extensions: defaultExts},
		},
		WindowsPaths: []PathRule{
			{Template: `%USERPROFILE%\.codex\log`, Recursive: false, Extensions: logOnlyExts},
			{Template: `%USERPROFILE%\.codex\sessions`, Recursive: true, Extensions: defaultExts},
			{Template: `%USERPROFILE%\.codex\archived_sessions`, Recursive: true, Extensions: defaultExts},
		},
		LinuxPaths: []PathRule{
			{Template: "~/.codex/log", Recursive: false, Extensions: logOnlyExts},
			{Template: "~/.codex/sessions", Recursive: true, Extensions: defaultExts},
			{Template: "~/.codex/archived_sessions", Recursive: true, Extensions: defaultExts},
		},
		DarwinInstalledDirs:  []string{"~/.codex/log", "~/.codex/sessions", "~/.codex"},
		WindowsInstalledDirs: []string{`%USERPROFILE%\.codex\log`, `%USERPROFILE%\.codex\sessions`, `%USERPROFILE%\.codex`},
		LinuxInstalledDirs:   []string{"~/.codex/log", "~/.codex/sessions", "~/.codex"},
	},
	{
		Name:        "agy",
		Aliases:     []string{"antigravity-cli"},
		Category:    "cli",
		Description: "Antigravity CLI logs",
		Format:      FormatPlain,
		EnvVars:     []string{"AGY_HOME", "GEMINI_HOME"},
		Binaries:    []string{"agy"},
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
		Name:        "agy-jobs",
		Category:    "cli",
		Description: "Antigravity CLI job logs under ~/agy-jobs",
		Format:      FormatPlain,
		DarwinPaths: []PathRule{
			{Template: "~/agy-jobs/*/agy*.log", Recursive: false, Extensions: logOutErrExts},
			{Template: "~/agy-jobs/*/*.out", Recursive: false, Extensions: logOutErrExts},
			{Template: "~/agy-jobs/*/*.err", Recursive: false, Extensions: logOutErrExts},
			{Template: "~/agy-jobs/*/logs/agy*.log", Recursive: false, Extensions: logOutErrExts},
		},
		WindowsPaths: []PathRule{
			{Template: `%USERPROFILE%\agy-jobs\*\agy*.log`, Recursive: false, Extensions: logOutErrExts},
			{Template: `%USERPROFILE%\agy-jobs\*\*.out`, Recursive: false, Extensions: logOutErrExts},
			{Template: `%USERPROFILE%\agy-jobs\*\*.err`, Recursive: false, Extensions: logOutErrExts},
			{Template: `%USERPROFILE%\agy-jobs\*\logs\agy*.log`, Recursive: false, Extensions: logOutErrExts},
		},
		LinuxPaths: []PathRule{
			{Template: "~/agy-jobs/*/agy*.log", Recursive: false, Extensions: logOutErrExts},
			{Template: "~/agy-jobs/*/*.out", Recursive: false, Extensions: logOutErrExts},
			{Template: "~/agy-jobs/*/*.err", Recursive: false, Extensions: logOutErrExts},
			{Template: "~/agy-jobs/*/logs/agy*.log", Recursive: false, Extensions: logOutErrExts},
		},
		DarwinInstalledDirs:  []string{"~/agy-jobs"},
		WindowsInstalledDirs: []string{`%USERPROFILE%\agy-jobs`},
		LinuxInstalledDirs:   []string{"~/agy-jobs"},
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
			{Template: "~/.dialtone-agent/logs", Recursive: false, Extensions: logOnlyExts},
			{Template: "~/.dialtone/plugins/agent", Recursive: false, Extensions: logOnlyExts},
			{Template: "~/.dialtone/plugins/agent/logs", Recursive: false, Extensions: logOnlyExts, TaskSubdirFile: "combined.log"},
		},
		WindowsPaths: []PathRule{
			{Template: `%LOCALAPPDATA%\dialtone-agent\logs`, Recursive: false, Extensions: logOnlyExts},
			{Template: `%USERPROFILE%\.dialtone\plugins\agent`, Recursive: false, Extensions: logOnlyExts},
			{Template: `%USERPROFILE%\.dialtone\plugins\agent\logs`, Recursive: false, Extensions: logOnlyExts, TaskSubdirFile: "combined.log"},
		},
		LinuxPaths: []PathRule{
			{Template: "~/.dialtone-agent/logs", Recursive: false, Extensions: logOnlyExts},
			{Template: "~/.dialtone/plugins/agent", Recursive: false, Extensions: logOnlyExts},
			{Template: "~/.dialtone/plugins/agent/logs", Recursive: false, Extensions: logOnlyExts, TaskSubdirFile: "combined.log"},
		},
		DarwinInstalledDirs:  []string{"~/.dialtone-agent/logs", "~/.dialtone-agent", "~/.dialtone/plugins/agent"},
		WindowsInstalledDirs: []string{`%LOCALAPPDATA%\dialtone-agent\logs`, `%LOCALAPPDATA%\dialtone-agent`, `%USERPROFILE%\.dialtone\plugins\agent`},
		LinuxInstalledDirs:   []string{"~/.dialtone-agent/logs", "~/.dialtone-agent", "~/.dialtone/plugins/agent"},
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
	{
		Name:        "os",
		Aliases:     []string{"system", "syslog"},
		Category:    "os",
		Description: "Operating system logs (macOS /var/log, Linux /var/log, Windows Logs)",
		Format:      FormatPlain,
		EnvVars:     []string{"DIALTONE_OS_LOGS_DIR"},
		DarwinPaths: []PathRule{
			{Template: "/var/log/system.log", Recursive: false, Extensions: logOnlyExts},
			{Template: "/var/log/wifi.log", Recursive: false, Extensions: logOnlyExts},
			{Template: "/var/log/install.log", Recursive: false, Extensions: logOnlyExts},
			{Template: "~/Library/Logs", Recursive: false, Extensions: logOnlyExts},
		},
		WindowsPaths: []PathRule{
			{Template: `C:\Windows\Logs\CBS`, Recursive: false, Extensions: logOnlyExts},
			{Template: `C:\Windows\Logs\DISM`, Recursive: false, Extensions: logOnlyExts},
			{Template: `C:\Windows\WindowsUpdate.log`, Recursive: false, Extensions: logOnlyExts},
		},
		LinuxPaths: []PathRule{
			{Template: "/var/log", Recursive: false, Extensions: logOnlyExts},
			{Template: "~/.local/state", Recursive: true, Extensions: logOnlyExts},
		},
		DarwinInstalledDirs:  []string{"/var/log"},
		WindowsInstalledDirs: []string{`C:\Windows\Logs`},
		LinuxInstalledDirs:   []string{"/var/log"},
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

// AgentAppNames returns the canonical app names covered by `dialtone logs agent`.
func AgentAppNames() []string {
	return []string{
		"agy",
		"agy-jobs",
		"codex-cli",
		"claude-code",
		"gemini-cli",
		"grok-cli",
		"dialtone-agent",
		"antigravity",
		"chatgpt",
		"claude",
		"grok-bot",
	}
}

// PathRulesForOS returns the PathRule list for the given OS.
func (a *AppSpec) PathRulesForOS(goos string) []PathRule {
	switch strings.ToLower(goos) {
	case "windows":
		return a.WindowsPaths
	case "darwin":
		return a.DarwinPaths
	default:
		return a.LinuxPaths
	}
}

func (a *AppSpec) installedDirsForOS(goos string) []string {
	switch strings.ToLower(goos) {
	case "windows":
		return a.WindowsInstalledDirs
	case "darwin":
		return a.DarwinInstalledDirs
	default:
		return a.LinuxInstalledDirs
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

// ResolvedCandidatePaths returns the deduplicated list of resolved candidate directories for an app,
// including dynamic install-location discovery (env vars, XDG dirs, PATH-relative dirs, extra roots).
func ResolvedCandidatePaths(env Env, spec *AppSpec) []string {
	seen := map[string]bool{}
	var out []string
	for _, rule := range EffectivePathRules(env, spec) {
		for _, expanded := range ExpandTemplate(env, rule.Template) {
			if !seen[expanded] {
				seen[expanded] = true
				out = append(out, expanded)
			}
		}
	}
	return out
}

// IsAppInstalled checks whether any known install directory, dynamic path, or candidate log directory exists.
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
	for _, rule := range DynamicPathRules(env, spec) {
		if _, err := os.Stat(rule.Template); err == nil {
			return true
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

	for _, rule := range EffectivePathRules(env, spec) {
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
// For dialtone-agent, fileName may also be a run/task ID matching either
// <UTC>-<cli>-<runid>.log or logs/<task-id>/combined.log.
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

	// Special case: dialtone-agent --file <run-id> -> <UTC>-<cli>-<runid>.log
	if spec.Name == "dialtone-agent" {
		for _, c := range candidates {
			if MatchAgentRunID(c.path, fileName) {
				return c.path, nil
			}
		}
	}
	return "", nil
}

// ExtractAgentRunID extracts a dialtone-agent run ID from either
// `<UTC>-<cli>-<runid>.log` or `.../logs/<runid>/(combined|stdout|stderr).log`.
func ExtractAgentRunID(path string) string {
	normalized := strings.ReplaceAll(strings.TrimSpace(path), "\\", "/")
	if normalized == "" {
		return ""
	}
	parts := strings.Split(normalized, "/")
	base := parts[len(parts)-1]
	lowerBase := strings.ToLower(base)

	// Subdirectory layout: .../logs/<runid>/combined.log (or stdout.log / stderr.log)
	if (lowerBase == "combined.log" || lowerBase == "stdout.log" || lowerBase == "stderr.log") && len(parts) >= 2 {
		parent := parts[len(parts)-2]
		if parent != "" && parent != "." && parent != ".." && strings.ToLower(parent) != "logs" {
			return parent
		}
	}

	// Flat layout: <UTC>-<cli>-<runid>.log (e.g. 20261207T204644Z-agy-a1c3138c.log)
	if strings.HasSuffix(lowerBase, ".log") {
		stem := base[:len(base)-len(".log")]
		firstDash := strings.IndexByte(stem, '-')
		if firstDash > 0 && looksLikeCompactUTC(stem[:firstDash]) {
			rest := stem[firstDash+1:]
			// Known CLI names that may contain a hyphen.
			for _, cli := range []string{"claude-code-", "codex-cli-", "gemini-cli-", "dialtone-agent-", "grok-bot-"} {
				if len(rest) > len(cli) && strings.EqualFold(rest[:len(cli)], cli) {
					return rest[len(cli):]
				}
			}
			if idx := strings.IndexByte(rest, '-'); idx > 0 && idx+1 < len(rest) {
				return rest[idx+1:]
			}
		}
	}
	return ""
}

func looksLikeCompactUTC(s string) bool {
	// Matches YYYYMMDDTHHMMSSZ (16 chars)
	if len(s) != 16 || s[8] != 'T' || (s[15] != 'Z' && s[15] != 'z') {
		return false
	}
	for i, r := range s {
		if i == 8 || i == 15 {
			continue
		}
		if r < '0' || r > '9' {
			return false
		}
	}
	return true
}

// MatchAgentRunID reports whether path belongs to the specified dialtone-agent run ID.
func MatchAgentRunID(path, runID string) bool {
	needle := strings.TrimSpace(runID)
	if needle == "" || strings.TrimSpace(path) == "" {
		return false
	}
	if extracted := ExtractAgentRunID(path); extracted != "" && strings.EqualFold(extracted, needle) {
		return true
	}
	normalized := strings.ReplaceAll(strings.TrimSpace(path), "\\", "/")
	parts := strings.Split(normalized, "/")
	base := parts[len(parts)-1]
	lowerBase := strings.ToLower(base)
	lowerNeedle := strings.ToLower(needle)

	// Direct filename match (<runid>.log or exact filename)
	if lowerBase == lowerNeedle || lowerBase == lowerNeedle+".log" {
		return true
	}
	// Suffix match for <UTC>-<cli>-<runid>.log
	if strings.HasSuffix(lowerBase, ".log") {
		stem := lowerBase[:len(lowerBase)-len(".log")]
		if strings.HasSuffix(stem, "-"+lowerNeedle) {
			return true
		}
	}
	// Subdirectory match: .../logs/<runid>/(combined|stdout|stderr).log
	if (lowerBase == "combined.log" || lowerBase == "stdout.log" || lowerBase == "stderr.log") && len(parts) >= 2 {
		if strings.EqualFold(parts[len(parts)-2], needle) {
			return true
		}
	}
	return false
}
