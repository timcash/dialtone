package applogs

import (
	"context"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
	"time"

	"github.com/timcash/dialtone/cli/internal/logfmt"
)

// DefaultLines is the default number of lines printed by dialtone logs.
const DefaultLines = 50

// Options holds parsed arguments for dialtone logs.
type Options struct {
	Command       string // "", "agent", "discover", "store", "capture", "query", "fetch", "index", "test", "doctor"
	App           string
	Lines          int
	Follow         bool
	FollowExplicit bool
	NoFollow       bool
	File           string
	Node          string
	List          bool
	Help          bool
	Timeout       time.Duration
	Agent         AgentOptions
	Discover      DiscoverOptions
	Store         StoreOptions
	Capture       CaptureOptions
	Query         QueryOptions
	Fetch         FetchOptions
	Index         IndexOptions
	SelfTest      SelfTestOptions
	IndexDir      string
	HostName      string
	APIBaseURL    string
	PeerOS        map[string]string
	DialtoneBin   string
	BlobClient    BlobClient
	NowFunc       func() time.Time
	ExecRunner    func(ctx context.Context, dialtoneBin string, args []string, stdout, stderr io.Writer) error
	DiscoverNodes func(ctx context.Context, env Env, opts Options) ([]MeshNode, string, error)
}

const logsUsageText = `Usage:
  dialtone logs <app> [-n 50] [--follow|--no-follow] [--timeout <secs>] [--file <name>] [--node <name>]
  dialtone logs --list [--node <name>]
  dialtone logs inventory [--category ai|all|os|cli|desktop] [--node <name>...] [--local] [--timeout 15s] [--json]
  dialtone logs discover [--all] [--node <name|all>...] [--category all|ai|os|cli|desktop] [--timeout 15s] [--json]
  dialtone logs agent [--since 30s] [--node <name>...] [--app <name>...] [--grep <text>] [-i] [-n 50] [--follow|--no-follow] [--timeout 15s] [--local] [--json]
  dialtone logs store [--since 20m] [--node <name|all>...] [--app <name>...] [--grep <text>] [-i] [-n 200] [--include-os] [--follow|--no-follow] [--local] [--dry-run] [--json]
  dialtone logs query [--node <peer>] [--host h] [--provider p] [--model m] [--app a] [--since <when>] [--until <when>] [--grep <text>] [--regex <re>] [-i] [--run <run-id>] [--sort time|host|app|provider|model] [--desc] [--limit N] [--follow|--no-follow] [--timeout <dur>] [--json]
  dialtone logs capture [--apps all|a,b] [-n 200] [--dry-run] [--every 15m] [--json]
  dialtone logs fetch <sha256-or-ticket>
  dialtone logs index publish [--json]
  dialtone logs index import <ticket> [--json]
  dialtone logs index sync --node <peer> [--json]
  dialtone logs test [--json] [--offline]
  dialtone logs doctor [--json]

Options:
  -n, --lines <N>     Number of recent lines to print (default: 50; capture default: 200)
  -f, --follow        Stream newly appended lines until interrupted or --timeout (default for text output)
  --no-follow         Print a finite snapshot and exit (for scripts; default when --json is set)
  --timeout <secs>    Stop follow after N seconds (or Go duration like 5s); per-node timeout for agent
  --file <name>       Read a specific log file by base name (or run/task id for dialtone-agent)
  --node <name>       Target a remote mesh node via dialtone exec (repeatable/comma list for agent)
  --list              List all supported apps, candidate paths, and newest log file
  --apps <list>       (capture) Comma-separated apps or "all" (default: all)
  --dry-run           (capture) Snapshot and redact without writing files or sharing blobs
  --every <duration>  (capture) Run capture repeatedly on an interval (e.g. 15m)
  --host <name>       (query/capture/index) Filter by or override host/node name
  --provider <name>   (query) Filter by provider (anthropic, openai, x, google, dialtone)
  --model <name>      (query) Filter by model substring
  --app <name>        (query/agent) Filter by app name or alias
  --since <when>      (query/agent) Lower time bound: duration (30s, 5m, 2h, 7d), RFC3339, or 2026-12-08T10:00
  --until <when>      (query) Upper time bound: duration (10m, 1h), RFC3339, or 2026-12-08T10:00
  --grep <substring>  (query/agent) Match redacted log lines containing substring
  --regex <pattern>   (query) Match redacted log lines against regular expression
  -i, --ignore-case   (query/agent) Case-insensitive matching for --grep and --regex
  --run <run-id>      (query) Filter to a specific dialtone-agent run ID
  --sort <field>      (query) Sort by time, host, app, provider, or model (default: time)
  --desc              (query) Reverse sort order (descending)
  --limit <N>         (query) Maximum number of rows or lines to print
  --local             (agent) Collect from the local node only without mesh fan-out
  --json              (agent/capture/query/index) Emit machine-readable JSON output
  -h, --help          Show help text (use "logs query --help" or "logs agent --help" for details)

Examples:
  dialtone logs agent
  dialtone logs agent --since 5m --node node-a,node-b --grep error -i
  dialtone logs query --app agy --since 2h --until 30m --grep timeout -i
  dialtone logs query --node node-c --run a1c3138c --json
  dialtone logs dialtone-agent --file a1c3138c
`

const queryUsageText = `Usage:
  dialtone logs query [flags]

Database-style log querying with combinable filters (AND semantics).

Data sources:
  - Index mode (default): queries captured chunk metadata in ~/.dialtone/logs-index/index.jsonl.
    When --run <run-id> is given, live dialtone-agent run files matching <UTC>-<cli>-<runid>.log
    and logs/<run-id>/combined.log are included alongside indexed records tagged with the run ID.
  - Line mode (--grep or --regex): scans redacted lines from live app log files on disk plus
    locally cached index chunk files. Redaction runs before pattern matching.
  - Line time rule: parsed line timestamp (UTC) when present, otherwise file mtime (UTC).
  - --node vs --host: --host filters records/files by host name locally; --node forwards the
    query to a remote mesh node via dialtone exec (falling back to ~/.dialtone/bin/dialtone).

Flags:
  --node <peer>       Run query on a target mesh node via dialtone exec (defaults --host to <peer>)
  --host <name>       Filter logs by host/node name
  --app <name>        Filter logs by app name or alias
  --provider <name>   Filter logs by provider (anthropic, openai, x, google, dialtone)
  --model <name>      Filter logs by model substring
  --since <when>      Start of time range: duration (30s, 2h, 7d), RFC3339, or 2026-12-08T10:00 (UTC)
  --until <when>      End of time range: duration (10m, 1h), RFC3339, or 2026-12-08T10:00 (UTC)
  --grep <substring>  Return redacted matching lines containing substring
  --regex <pattern>   Return redacted matching lines matching Go regexp
  -i, --ignore-case   Case-insensitive matching for --grep and --regex
  --run <run-id>      Filter by dialtone-agent run ID (<UTC>-<cli>-<runid>.log, logs/<id>/combined.log, or index run_id)
  --sort <field>      Sort by time, host, app, provider, or model (default: time)
  --desc              Reverse sort order (descending)
  --limit <N>         Maximum number of rows or matching lines to return
  --index-dir <dir>   Override local index directory (default: ~/.dialtone/logs-index)
  --json              Emit machine-readable JSON output
  -h, --help          Show this help text

Examples:
  dialtone logs query --host node-a --since 2h
  dialtone logs query --node node-b --app claude-code --since 2026-12-08T10:00 --until 2026-12-08T12:00
  dialtone logs query --app agy --grep "rate limit" -i --since 1h
  dialtone logs query --regex "status=(4|5)[0-9]{2}" --limit 50 --json
  dialtone logs query --run a1c3138c
  dialtone logs query --run a1c3138c --grep "FAIL" -i
`

const agentUsageText = `Usage:
  dialtone logs agent [flags]

Collect recent redacted log lines from all AI agents across every mesh node on the
active Dialtone channel.

Covered agent apps:
  agy, agy-jobs, codex-cli, claude-code, gemini-cli, grok-cli, dialtone-agent,
  antigravity, chatgpt, claude, grok-bot

Behavior:
  - Default window: past 30 seconds (--since 30s).
  - Node discovery: queries local loopback /api/mesh (fallback: dialtone probe --json).
  - Collection: collects local node directly and remote nodes in parallel via dialtone exec
    using full-path binary fallback (~/.dialtone/bin/dialtone or %USERPROFILE%\.dialtone\bin\dialtone.exe).
  - Tolerance: unreachable nodes never fail the command; output ends with a summary of
    reached and unreachable nodes (and --json includes a nodes status array).
  - Line format: [<node>/<app>] <RFC3339-UTC> <redacted-line>
  - Line time rule: parsed line timestamp (UTC) when present, otherwise file mtime (UTC).
  - Redaction: always ON for both local and remote output.

Flags:
  --since <when>      Lookback window (default: 30s; e.g. 5m, 1h, RFC3339, or 2026-12-08T10:00)
  --node <name>       Target specific mesh node(s) (repeatable or comma-separated)
  --app <name>        Filter to specific agent app(s) (repeatable or comma-separated; accepts aliases)
  --grep <substring>  Filter redacted lines containing substring
  -i, --ignore-case   Case-insensitive --grep matching
  -n, --lines <N>     Per-source (per app per node) line cap (default: 50)
  --timeout <dur>     Per-node remote collection timeout (default: 15s)
  --local             Collect from the local node only without mesh fan-out
  --json              Emit structured JSON with nodes status and matching lines
  -h, --help          Show this help text

Examples:
  dialtone logs agent
  dialtone logs agent --since 5m
  dialtone logs agent --since 10m --node node-a,node-b --app agy,claude-code
  dialtone logs agent --since 5m --grep error -i -n 20 --json
`

const discoverUsageText = `Usage:
  dialtone logs discover [--all] [--node <peer|all>...] [--category all|ai|os|cli|desktop] [--timeout 15s] [--json]

Read-only search and index of OS and AI tool log locations on one host or across all mesh nodes.
Discovers standard paths plus custom install locations via:
  - DIALTONE_LOGS_<APP>_DIR (per-app override)
  - App env vars (GROK_HOME, CODEX_HOME, CLAUDE_CONFIG_DIR, GROK_BOT_HOME, ANTIGRAVITY_HOME, AGY_HOME, GEMINI_HOME)
  - XDG_CONFIG_HOME / XDG_DATA_HOME / XDG_STATE_HOME
  - DIALTONE_LOGS_EXTRA_ROOTS (custom root directories)
  - Executable PATH sibling logs/log directories

Does not pull, copy, or store any log contents.

Flags:
  --all               Scan every reachable mesh node on the active channel in parallel
  --node <peer|all>   Run discovery on specific mesh node(s) or "all" (repeatable/comma list)
  --local             Scan local host only without mesh fan-out
  --category <name>   Filter by category: all, ai, os, cli, desktop (default: all)
  --timeout <dur>     Per-node remote discovery timeout when scanning the mesh (default: 15s)
  --host <name>       Override local host label
  --json              Emit structured JSON report
  -h, --help          Show this help text
`

const inventoryUsageText = `Usage:
  dialtone logs inventory [--category ai|all|os|cli|desktop] [--node <peer>...] [--local] [--timeout 15s] [--json]

List all mesh hosts that have agent (or OS) logs available along with file counts,
latest modified timestamps, and exact on-disk locations without pulling or storing any log contents.

Flags:
  --category <name>   Filter by category: ai, all, os, cli, desktop (default: ai)
  --node <peer>       Target specific mesh node(s) (repeatable or comma-separated)
  --local             Inspect the local host only without mesh fan-out
  --timeout <dur>     Per-node remote discovery timeout (default: 15s)
  --host <name>       Override local host label
  --json              Emit structured fleet JSON report
  -h, --help          Show this help text

Examples:
  dialtone logs inventory
  dialtone logs inventory --category all
  dialtone logs inventory --node node-a,node-b --json
`

const storeUsageText = `Usage:
  dialtone logs store [--since 20m] [--node <peer|all>...] [--app <name>...] [--grep <text>] [-i] [-n 200] [--include-os] [--local] [--dry-run] [--json]

Pull a redacted log slice on demand (across one node, all mesh nodes, or --local)
and explicitly store it as a Dialtone blob (iroh-blobs) plus local index record.

Flags:
  --since <when>      Lookback window (default: 20m; e.g. 5m, 20m, 2h, RFC3339)
  --node <name|all>   Target specific mesh node(s) or "all" (default: all mesh nodes)
  --app <name>        Filter to specific app(s) (repeatable or comma-separated; accepts aliases)
  --include-os        Include OS logs alongside AI agent logs
  --grep <substring>  Filter redacted lines containing substring
  -i, --ignore-case   Case-insensitive --grep matching
  -n, --lines <N>     Per-source line cap (default: 200)
  --timeout <dur>     Per-node remote collection timeout (default: 15s)
  --local             Collect from the local node only without mesh fan-out
  --dry-run           Pull and hash redacted lines without writing chunks or sharing a blob
  --index-dir <dir>   Override local index directory (default: ~/.dialtone/logs-index)
  --host <name>       Override local host label
  --json              Emit structured JSON with sha256, blob_ticket, and nodes status
  -h, --help          Show this help text

Examples:
  dialtone logs store --since 20m
  dialtone logs store --since 20m --include-os --json
  dialtone logs store --since 20m --node node-a --app grok-cli,claude-code
  dialtone logs store --since 20m --dry-run
`

// ParseArgs parses dialtone logs arguments regardless of flag/positional ordering.
func ParseArgs(args []string) (Options, error) {
	opts := Options{
		Lines:  DefaultLines,
		Follow: true,
	}

	if len(args) > 0 {
		switch strings.ToLower(strings.TrimSpace(args[0])) {
		case "agent":
			return parseAgentArgs(args[1:])
		case "inventory":
			return parseDiscoverArgs("inventory", true, "ai", args[1:])
		case "discover":
			return parseDiscoverArgs("discover", false, "all", args[1:])
		case "store":
			return parseStoreArgs(args[1:])
		case "capture":
			return parseCaptureArgs(args[1:])
		case "query":
			return parseQueryArgs(args[1:])
		case "fetch":
			return parseFetchArgs(args[1:])
		case "index":
			return parseIndexArgs(args[1:])
		case "test":
			return parseSelfTestArgs("test", args[1:])
		case "doctor":
			return parseSelfTestArgs("doctor", args[1:])
		}
	}

	for i := 0; i < len(args); i++ {
		arg := args[i]
		switch {
		case arg == "-h" || arg == "--help" || arg == "help":
			opts.Help = true
		case arg == "--list" || arg == "-l":
			opts.List = true
		case arg == "--follow" || arg == "-f":
			opts.Follow = true
			opts.FollowExplicit = true
			opts.NoFollow = false
		case arg == "--no-follow":
			opts.Follow = false
			opts.NoFollow = true
		case arg == "-n" || arg == "--lines":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag %s requires a value", arg)
			}
			i++
			n, err := parsePositiveInt(args[i], arg)
			if err != nil {
				return opts, err
			}
			opts.Lines = n
		case strings.HasPrefix(arg, "-n="):
			n, err := parsePositiveInt(strings.TrimPrefix(arg, "-n="), "-n")
			if err != nil {
				return opts, err
			}
			opts.Lines = n
		case strings.HasPrefix(arg, "--lines="):
			n, err := parsePositiveInt(strings.TrimPrefix(arg, "--lines="), "--lines")
			if err != nil {
				return opts, err
			}
			opts.Lines = n
		case arg == "--file":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --file requires a value")
			}
			i++
			opts.File = args[i]
		case strings.HasPrefix(arg, "--file="):
			opts.File = strings.TrimPrefix(arg, "--file=")
		case arg == "--node":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --node requires a value")
			}
			i++
			opts.Node = strings.TrimSpace(args[i])
		case strings.HasPrefix(arg, "--node="):
			opts.Node = strings.TrimSpace(strings.TrimPrefix(arg, "--node="))
		case arg == "--timeout":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --timeout requires a value")
			}
			i++
			d, err := parseTimeoutArg(args[i])
			if err != nil {
				return opts, err
			}
			opts.Timeout = d
		case strings.HasPrefix(arg, "--timeout="):
			d, err := parseTimeoutArg(strings.TrimPrefix(arg, "--timeout="))
			if err != nil {
				return opts, err
			}
			opts.Timeout = d
		case strings.HasPrefix(arg, "-"):
			return opts, fmt.Errorf("unknown flag %q", arg)
		default:
			if opts.App != "" {
				return opts, fmt.Errorf("unexpected extra argument %q", arg)
			}
			opts.App = strings.TrimSpace(arg)
		}
	}

	if opts.List || opts.Help {
		opts.Follow = false
	}
	return opts, nil
}

func parseAgentArgs(args []string) (Options, error) {
	opts := Options{
		Command: "agent",
		Agent: AgentOptions{
			Since:   DefaultAgentWindow,
			Lines:   DefaultAgentLinesPerSource,
			Timeout: DefaultAgentNodeTimeout,
		},
	}
	timeoutExplicit := false
	for i := 0; i < len(args); i++ {
		arg := args[i]
		switch {
		case arg == "-h" || arg == "--help" || arg == "help":
			opts.Help = true
		case arg == "--json":
			opts.Agent.JSON = true
		case arg == "--follow" || arg == "-f":
			opts.Agent.Follow = true
			opts.Agent.FollowExplicit = true
			opts.Agent.NoFollow = false
		case arg == "--no-follow":
			opts.Agent.Follow = false
			opts.Agent.NoFollow = true
		case arg == "--local":
			opts.Agent.LocalOnly = true
		case arg == "-i" || arg == "--ignore-case":
			opts.Agent.IgnoreCase = true
		case arg == "--since":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --since requires a value")
			}
			i++
			opts.Agent.Since = strings.TrimSpace(args[i])
		case strings.HasPrefix(arg, "--since="):
			opts.Agent.Since = strings.TrimSpace(strings.TrimPrefix(arg, "--since="))
		case arg == "--node":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --node requires a value")
			}
			i++
			opts.Agent.Nodes = append(opts.Agent.Nodes, strings.TrimSpace(args[i]))
		case strings.HasPrefix(arg, "--node="):
			opts.Agent.Nodes = append(opts.Agent.Nodes, strings.TrimSpace(strings.TrimPrefix(arg, "--node=")))
		case arg == "--app":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --app requires a value")
			}
			i++
			opts.Agent.Apps = append(opts.Agent.Apps, strings.TrimSpace(args[i]))
		case strings.HasPrefix(arg, "--app="):
			opts.Agent.Apps = append(opts.Agent.Apps, strings.TrimSpace(strings.TrimPrefix(arg, "--app=")))
		case arg == "--grep":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --grep requires a value")
			}
			i++
			opts.Agent.Grep = args[i]
		case strings.HasPrefix(arg, "--grep="):
			opts.Agent.Grep = strings.TrimPrefix(arg, "--grep=")
		case arg == "-n" || arg == "--lines":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag %s requires a value", arg)
			}
			i++
			n, err := parsePositiveInt(args[i], arg)
			if err != nil {
				return opts, err
			}
			opts.Agent.Lines = n
		case strings.HasPrefix(arg, "-n="):
			n, err := parsePositiveInt(strings.TrimPrefix(arg, "-n="), "-n")
			if err != nil {
				return opts, err
			}
			opts.Agent.Lines = n
		case strings.HasPrefix(arg, "--lines="):
			n, err := parsePositiveInt(strings.TrimPrefix(arg, "--lines="), "--lines")
			if err != nil {
				return opts, err
			}
			opts.Agent.Lines = n
		case arg == "--timeout":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --timeout requires a value")
			}
			i++
			d, err := parseTimeoutArg(args[i])
			if err != nil {
				return opts, err
			}
			opts.Agent.Timeout = d
			timeoutExplicit = true
		case strings.HasPrefix(arg, "--timeout="):
			d, err := parseTimeoutArg(strings.TrimPrefix(arg, "--timeout="))
			if err != nil {
				return opts, err
			}
			opts.Agent.Timeout = d
			timeoutExplicit = true
		case arg == "--host":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --host requires a value")
			}
			i++
			opts.HostName = strings.TrimSpace(args[i])
		case strings.HasPrefix(arg, "--host="):
			opts.HostName = strings.TrimSpace(strings.TrimPrefix(arg, "--host="))
		default:
			return opts, fmt.Errorf("unknown agent argument %q", arg)
		}
	}
	if timeoutExplicit {
		opts.Agent.FollowTimeout = opts.Agent.Timeout
	}
	if opts.Agent.NoFollow {
		opts.Agent.Follow = false
	} else if opts.Agent.JSON {
		opts.Agent.Follow = opts.Agent.FollowExplicit
	} else {
		opts.Agent.Follow = true
	}
	return opts, nil
}

func parseDiscoverArgs(cmdName string, defaultAll bool, defaultCategory string, args []string) (Options, error) {
	opts := Options{
		Command: cmdName,
		Discover: DiscoverOptions{
			All:      defaultAll,
			Category: defaultCategory,
			Timeout:  DefaultAgentNodeTimeout,
		},
	}
	var rawNodes []string
	for i := 0; i < len(args); i++ {
		arg := args[i]
		switch {
		case arg == "-h" || arg == "--help" || arg == "help":
			opts.Help = true
		case arg == "--json":
			opts.Discover.JSON = true
		case arg == "--all" || arg == "--mesh":
			opts.Discover.All = true
		case arg == "--local":
			opts.Discover.LocalOnly = true
		case arg == "--node":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --node requires a value")
			}
			i++
			rawNodes = append(rawNodes, strings.TrimSpace(args[i]))
		case strings.HasPrefix(arg, "--node="):
			rawNodes = append(rawNodes, strings.TrimSpace(strings.TrimPrefix(arg, "--node=")))
		case arg == "--category":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --category requires a value")
			}
			i++
			opts.Discover.Category = strings.ToLower(strings.TrimSpace(args[i]))
		case strings.HasPrefix(arg, "--category="):
			opts.Discover.Category = strings.ToLower(strings.TrimSpace(strings.TrimPrefix(arg, "--category=")))
		case arg == "--timeout":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --timeout requires a value")
			}
			i++
			d, err := parseTimeoutArg(args[i])
			if err != nil {
				return opts, err
			}
			opts.Discover.Timeout = d
		case strings.HasPrefix(arg, "--timeout="):
			d, err := parseTimeoutArg(strings.TrimPrefix(arg, "--timeout="))
			if err != nil {
				return opts, err
			}
			opts.Discover.Timeout = d
		case arg == "--host":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --host requires a value")
			}
			i++
			opts.HostName = strings.TrimSpace(args[i])
		case strings.HasPrefix(arg, "--host="):
			opts.HostName = strings.TrimSpace(strings.TrimPrefix(arg, "--host="))
		default:
			return opts, fmt.Errorf("unknown %s argument %q", cmdName, arg)
		}
	}
	if len(rawNodes) == 1 && !strings.Contains(rawNodes[0], ",") && !opts.Discover.All {
		if strings.EqualFold(rawNodes[0], "all") {
			opts.Discover.All = true
		} else {
			opts.Discover.Node = rawNodes[0]
		}
	} else if len(rawNodes) > 0 {
		opts.Discover.Nodes = rawNodes
	}
	switch opts.Discover.Category {
	case "", "all", "ai", "os", "cli", "desktop":
	default:
		return opts, fmt.Errorf("invalid --category %q (valid: all, ai, os, cli, desktop)", opts.Discover.Category)
	}
	return opts, nil
}

func parseStoreArgs(args []string) (Options, error) {
	opts := Options{
		Command: "store",
		Store: StoreOptions{
			Since:   "20m",
			Lines:   DefaultCaptureLines,
			Timeout: DefaultAgentNodeTimeout,
		},
	}
	timeoutExplicit := false
	for i := 0; i < len(args); i++ {
		arg := args[i]
		switch {
		case arg == "-h" || arg == "--help" || arg == "help":
			opts.Help = true
		case arg == "--json":
			opts.Store.JSON = true
		case arg == "--follow" || arg == "-f":
			opts.Store.Follow = true
			opts.Store.FollowExplicit = true
			opts.Store.NoFollow = false
		case arg == "--no-follow":
			opts.Store.Follow = false
			opts.Store.NoFollow = true
		case arg == "--local":
			opts.Store.LocalOnly = true
		case arg == "--dry-run":
			opts.Store.DryRun = true
		case arg == "--include-os":
			opts.Store.IncludeOS = true
		case arg == "-i" || arg == "--ignore-case":
			opts.Store.IgnoreCase = true
		case arg == "--since":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --since requires a value")
			}
			i++
			opts.Store.Since = strings.TrimSpace(args[i])
		case strings.HasPrefix(arg, "--since="):
			opts.Store.Since = strings.TrimSpace(strings.TrimPrefix(arg, "--since="))
		case arg == "--node":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --node requires a value")
			}
			i++
			opts.Store.Nodes = append(opts.Store.Nodes, strings.TrimSpace(args[i]))
		case strings.HasPrefix(arg, "--node="):
			opts.Store.Nodes = append(opts.Store.Nodes, strings.TrimSpace(strings.TrimPrefix(arg, "--node=")))
		case arg == "--app":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --app requires a value")
			}
			i++
			opts.Store.Apps = append(opts.Store.Apps, strings.TrimSpace(args[i]))
		case strings.HasPrefix(arg, "--app="):
			opts.Store.Apps = append(opts.Store.Apps, strings.TrimSpace(strings.TrimPrefix(arg, "--app=")))
		case arg == "--grep":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --grep requires a value")
			}
			i++
			opts.Store.Grep = args[i]
		case strings.HasPrefix(arg, "--grep="):
			opts.Store.Grep = strings.TrimPrefix(arg, "--grep=")
		case arg == "-n" || arg == "--lines":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag %s requires a value", arg)
			}
			i++
			n, err := parsePositiveInt(args[i], arg)
			if err != nil {
				return opts, err
			}
			opts.Store.Lines = n
		case strings.HasPrefix(arg, "-n="):
			n, err := parsePositiveInt(strings.TrimPrefix(arg, "-n="), "-n")
			if err != nil {
				return opts, err
			}
			opts.Store.Lines = n
		case strings.HasPrefix(arg, "--lines="):
			n, err := parsePositiveInt(strings.TrimPrefix(arg, "--lines="), "--lines")
			if err != nil {
				return opts, err
			}
			opts.Store.Lines = n
		case arg == "--timeout":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --timeout requires a value")
			}
			i++
			d, err := parseTimeoutArg(args[i])
			if err != nil {
				return opts, err
			}
			opts.Store.Timeout = d
			timeoutExplicit = true
		case strings.HasPrefix(arg, "--timeout="):
			d, err := parseTimeoutArg(strings.TrimPrefix(arg, "--timeout="))
			if err != nil {
				return opts, err
			}
			opts.Store.Timeout = d
			timeoutExplicit = true
		case arg == "--index-dir":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --index-dir requires a value")
			}
			i++
			opts.IndexDir = strings.TrimSpace(args[i])
		case strings.HasPrefix(arg, "--index-dir="):
			opts.IndexDir = strings.TrimSpace(strings.TrimPrefix(arg, "--index-dir="))
		case arg == "--host":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --host requires a value")
			}
			i++
			opts.HostName = strings.TrimSpace(args[i])
		case strings.HasPrefix(arg, "--host="):
			opts.HostName = strings.TrimSpace(strings.TrimPrefix(arg, "--host="))
		default:
			return opts, fmt.Errorf("unknown store argument %q", arg)
		}
	}
	if timeoutExplicit {
		opts.Store.FollowTimeout = opts.Store.Timeout
	}
	if opts.Store.NoFollow {
		opts.Store.Follow = false
	} else if opts.Store.JSON {
		opts.Store.Follow = opts.Store.FollowExplicit
	} else {
		opts.Store.Follow = true
	}
	return opts, nil
}

func parseCaptureArgs(args []string) (Options, error) {
	opts := Options{
		Command: "capture",
		Capture: CaptureOptions{
			Apps:  "all",
			Lines: DefaultCaptureLines,
		},
	}
	for i := 0; i < len(args); i++ {
		arg := args[i]
		switch {
		case arg == "-h" || arg == "--help" || arg == "help":
			opts.Help = true
		case arg == "--dry-run":
			opts.Capture.DryRun = true
		case arg == "--json":
			opts.Capture.JSON = true
		case arg == "--apps":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --apps requires a value")
			}
			i++
			opts.Capture.Apps = strings.TrimSpace(args[i])
		case strings.HasPrefix(arg, "--apps="):
			opts.Capture.Apps = strings.TrimSpace(strings.TrimPrefix(arg, "--apps="))
		case arg == "-n" || arg == "--lines":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag %s requires a value", arg)
			}
			i++
			n, err := parsePositiveInt(args[i], arg)
			if err != nil {
				return opts, err
			}
			opts.Capture.Lines = n
		case strings.HasPrefix(arg, "-n="):
			n, err := parsePositiveInt(strings.TrimPrefix(arg, "-n="), "-n")
			if err != nil {
				return opts, err
			}
			opts.Capture.Lines = n
		case strings.HasPrefix(arg, "--lines="):
			n, err := parsePositiveInt(strings.TrimPrefix(arg, "--lines="), "--lines")
			if err != nil {
				return opts, err
			}
			opts.Capture.Lines = n
		case arg == "--every":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --every requires a duration (e.g. 15m)")
			}
			i++
			d, err := parsePositiveDuration(args[i], "--every")
			if err != nil {
				return opts, err
			}
			opts.Capture.Every = d
		case strings.HasPrefix(arg, "--every="):
			d, err := parsePositiveDuration(strings.TrimPrefix(arg, "--every="), "--every")
			if err != nil {
				return opts, err
			}
			opts.Capture.Every = d
		case arg == "--host":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --host requires a value")
			}
			i++
			opts.HostName = strings.TrimSpace(args[i])
		case strings.HasPrefix(arg, "--host="):
			opts.HostName = strings.TrimSpace(strings.TrimPrefix(arg, "--host="))
		case arg == "--index-dir":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --index-dir requires a value")
			}
			i++
			opts.IndexDir = strings.TrimSpace(args[i])
		case strings.HasPrefix(arg, "--index-dir="):
			opts.IndexDir = strings.TrimSpace(strings.TrimPrefix(arg, "--index-dir="))
		default:
			return opts, fmt.Errorf("unknown capture argument %q", arg)
		}
	}
	return opts, nil
}

func parseQueryArgs(args []string) (Options, error) {
	opts := Options{
		Command: "query",
		Query: QueryOptions{
			Sort: "time",
		},
	}
	for i := 0; i < len(args); i++ {
		arg := args[i]
		switch {
		case arg == "-h" || arg == "--help" || arg == "help":
			opts.Help = true
		case arg == "--desc":
			opts.Query.Desc = true
		case arg == "--json":
			opts.Query.JSON = true
		case arg == "--follow" || arg == "-f":
			opts.Query.Follow = true
			opts.Query.FollowExplicit = true
			opts.Query.NoFollow = false
		case arg == "--no-follow":
			opts.Query.Follow = false
			opts.Query.NoFollow = true
		case arg == "--timeout":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --timeout requires a value")
			}
			i++
			d, err := parseTimeoutArg(args[i])
			if err != nil {
				return opts, err
			}
			opts.Query.Timeout = d
		case strings.HasPrefix(arg, "--timeout="):
			d, err := parseTimeoutArg(strings.TrimPrefix(arg, "--timeout="))
			if err != nil {
				return opts, err
			}
			opts.Query.Timeout = d
		case arg == "-i" || arg == "--ignore-case":
			opts.Query.IgnoreCase = true
		case arg == "--host":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --host requires a value")
			}
			i++
			opts.Query.Host = strings.TrimSpace(args[i])
		case strings.HasPrefix(arg, "--host="):
			opts.Query.Host = strings.TrimSpace(strings.TrimPrefix(arg, "--host="))
		case arg == "--node":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --node requires a value")
			}
			i++
			opts.Query.Node = strings.TrimSpace(args[i])
		case strings.HasPrefix(arg, "--node="):
			opts.Query.Node = strings.TrimSpace(strings.TrimPrefix(arg, "--node="))
		case arg == "--provider":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --provider requires a value")
			}
			i++
			opts.Query.Provider = strings.TrimSpace(args[i])
		case strings.HasPrefix(arg, "--provider="):
			opts.Query.Provider = strings.TrimSpace(strings.TrimPrefix(arg, "--provider="))
		case arg == "--model":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --model requires a value")
			}
			i++
			opts.Query.Model = strings.TrimSpace(args[i])
		case strings.HasPrefix(arg, "--model="):
			opts.Query.Model = strings.TrimSpace(strings.TrimPrefix(arg, "--model="))
		case arg == "--app":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --app requires a value")
			}
			i++
			opts.Query.App = strings.TrimSpace(args[i])
		case strings.HasPrefix(arg, "--app="):
			opts.Query.App = strings.TrimSpace(strings.TrimPrefix(arg, "--app="))
		case arg == "--since":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --since requires a value")
			}
			i++
			opts.Query.Since = strings.TrimSpace(args[i])
		case strings.HasPrefix(arg, "--since="):
			opts.Query.Since = strings.TrimSpace(strings.TrimPrefix(arg, "--since="))
		case arg == "--until":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --until requires a value")
			}
			i++
			opts.Query.Until = strings.TrimSpace(args[i])
		case strings.HasPrefix(arg, "--until="):
			opts.Query.Until = strings.TrimSpace(strings.TrimPrefix(arg, "--until="))
		case arg == "--grep":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --grep requires a value")
			}
			i++
			opts.Query.Grep = args[i]
		case strings.HasPrefix(arg, "--grep="):
			opts.Query.Grep = strings.TrimPrefix(arg, "--grep=")
		case arg == "--regex":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --regex requires a value")
			}
			i++
			opts.Query.Regex = args[i]
		case strings.HasPrefix(arg, "--regex="):
			opts.Query.Regex = strings.TrimPrefix(arg, "--regex=")
		case arg == "--run":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --run requires a value")
			}
			i++
			opts.Query.Run = strings.TrimSpace(args[i])
		case strings.HasPrefix(arg, "--run="):
			opts.Query.Run = strings.TrimSpace(strings.TrimPrefix(arg, "--run="))
		case arg == "--sort":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --sort requires a value")
			}
			i++
			opts.Query.Sort = strings.TrimSpace(args[i])
		case strings.HasPrefix(arg, "--sort="):
			opts.Query.Sort = strings.TrimSpace(strings.TrimPrefix(arg, "--sort="))
		case arg == "--limit":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --limit requires a value")
			}
			i++
			n, err := parsePositiveInt(args[i], "--limit")
			if err != nil {
				return opts, err
			}
			opts.Query.Limit = n
		case strings.HasPrefix(arg, "--limit="):
			n, err := parsePositiveInt(strings.TrimPrefix(arg, "--limit="), "--limit")
			if err != nil {
				return opts, err
			}
			opts.Query.Limit = n
		case arg == "--index-dir":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --index-dir requires a value")
			}
			i++
			opts.IndexDir = strings.TrimSpace(args[i])
		case strings.HasPrefix(arg, "--index-dir="):
			opts.IndexDir = strings.TrimSpace(strings.TrimPrefix(arg, "--index-dir="))
		default:
			return opts, fmt.Errorf("unknown query argument %q", arg)
		}
	}
	if opts.Query.NoFollow {
		opts.Query.Follow = false
	} else if opts.Query.JSON {
		opts.Query.Follow = opts.Query.FollowExplicit
	} else {
		opts.Query.Follow = true
	}
	return opts, nil
}

func parseFetchArgs(args []string) (Options, error) {
	opts := Options{
		Command: "fetch",
	}
	for i := 0; i < len(args); i++ {
		arg := args[i]
		switch {
		case arg == "-h" || arg == "--help" || arg == "help":
			opts.Help = true
		case arg == "--index-dir":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --index-dir requires a value")
			}
			i++
			opts.IndexDir = strings.TrimSpace(args[i])
		case strings.HasPrefix(arg, "--index-dir="):
			opts.IndexDir = strings.TrimSpace(strings.TrimPrefix(arg, "--index-dir="))
		case strings.HasPrefix(arg, "-"):
			return opts, fmt.Errorf("unknown fetch flag %q", arg)
		default:
			if opts.Fetch.Target != "" {
				return opts, fmt.Errorf("unexpected extra fetch argument %q", arg)
			}
			opts.Fetch.Target = strings.TrimSpace(arg)
		}
	}
	return opts, nil
}

func parseIndexArgs(args []string) (Options, error) {
	opts := Options{
		Command: "index",
	}
	for i := 0; i < len(args); i++ {
		arg := args[i]
		switch {
		case arg == "-h" || arg == "--help" || arg == "help":
			opts.Help = true
		case arg == "--json":
			opts.Index.JSON = true
		case arg == "--node":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --node requires a value")
			}
			i++
			opts.Index.Node = strings.TrimSpace(args[i])
		case strings.HasPrefix(arg, "--node="):
			opts.Index.Node = strings.TrimSpace(strings.TrimPrefix(arg, "--node="))
		case arg == "--host":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --host requires a value")
			}
			i++
			opts.HostName = strings.TrimSpace(args[i])
		case strings.HasPrefix(arg, "--host="):
			opts.HostName = strings.TrimSpace(strings.TrimPrefix(arg, "--host="))
		case arg == "--index-dir":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --index-dir requires a value")
			}
			i++
			opts.IndexDir = strings.TrimSpace(args[i])
		case strings.HasPrefix(arg, "--index-dir="):
			opts.IndexDir = strings.TrimSpace(strings.TrimPrefix(arg, "--index-dir="))
		case strings.HasPrefix(arg, "-"):
			return opts, fmt.Errorf("unknown index flag %q", arg)
		default:
			if opts.Index.Action == "" {
				opts.Index.Action = strings.ToLower(strings.TrimSpace(arg))
			} else if opts.Index.Action == "import" && opts.Index.Ticket == "" {
				opts.Index.Ticket = strings.TrimSpace(arg)
			} else {
				return opts, fmt.Errorf("unexpected extra index argument %q", arg)
			}
		}
	}
	return opts, nil
}

func parsePositiveDuration(raw, flagName string) (time.Duration, error) {
	s := strings.TrimSpace(raw)
	d, err := time.ParseDuration(s)
	if err != nil || d <= 0 {
		return 0, fmt.Errorf("invalid %s %q (use Go duration like 15m or 30s)", flagName, raw)
	}
	return d, nil
}

func parsePositiveInt(raw, flagName string) (int, error) {
	n, err := strconv.Atoi(strings.TrimSpace(raw))
	if err != nil || n <= 0 {
		return 0, fmt.Errorf("%s expects a positive integer (got %q)", flagName, raw)
	}
	return n, nil
}

func parseTimeoutArg(raw string) (time.Duration, error) {
	s := strings.TrimSpace(raw)
	if s == "" {
		return 0, fmt.Errorf("--timeout requires a positive duration or seconds")
	}
	if secs, err := strconv.ParseFloat(s, 64); err == nil {
		if secs <= 0 {
			return 0, fmt.Errorf("--timeout must be > 0 (got %q)", raw)
		}
		return time.Duration(secs * float64(time.Second)), nil
	}
	d, err := time.ParseDuration(s)
	if err != nil || d <= 0 {
		return 0, fmt.Errorf("invalid --timeout %q (use seconds like 5 or Go duration like 5s)", raw)
	}
	return d, nil
}

// Run executes the logs command and returns the process exit code.
func Run(ctx context.Context, env Env, opts Options, stdout, stderr io.Writer) int {
	if opts.Lines <= 0 {
		opts.Lines = DefaultLines
	}

	if opts.Help {
		switch opts.Command {
		case "query":
			_, _ = io.WriteString(stdout, queryUsageText)
		case "agent":
			_, _ = io.WriteString(stdout, agentUsageText)
		case "discover":
			_, _ = io.WriteString(stdout, discoverUsageText)
		case "inventory":
			_, _ = io.WriteString(stdout, inventoryUsageText)
		case "store":
			_, _ = io.WriteString(stdout, storeUsageText)
		default:
			_, _ = io.WriteString(stdout, logsUsageText)
			_, _ = fmt.Fprintf(stdout, "\nApps:\n  %s\n", strings.Join(ValidAppNames(), ", "))
		}
		return 0
	}

	switch opts.Command {
	case "agent":
		return runAgent(ctx, env, opts, stdout, stderr)
	case "discover", "inventory":
		return runDiscover(ctx, env, opts, stdout, stderr)
	case "store":
		return runStore(ctx, env, opts, stdout, stderr)
	case "capture":
		return runCapture(ctx, env, opts, stdout, stderr)
	case "query":
		return runQuery(ctx, env, opts, stdout, stderr)
	case "fetch":
		return runFetch(ctx, env, opts, stdout, stderr)
	case "index":
		return runIndex(ctx, env, opts, stdout, stderr)
	case "test":
		return runSelfTest(ctx, opts, stdout, stderr)
	case "doctor":
		return runDoctor(env, opts, stdout, stderr)
	}

	if opts.Node != "" {
		return runRemoteNode(ctx, env, opts, stdout, stderr)
	}

	if opts.List {
		return runList(env, stdout)
	}

	if opts.App == "" {
		logfmt.Error(stderr, "dialtone logs: missing <app> name (or pass --list); valid apps: %s", strings.Join(ValidAppNames(), ", "))
		return 2
	}

	spec, ok := ResolveApp(opts.App)
	if !ok {
		logfmt.Error(stderr, "dialtone logs: unknown app %q; valid apps: %s (aliases: %s)", opts.App, strings.Join(ValidAppNames(), ", "), strings.Join(ValidAppAliases(), ", "))
		return 2
	}

	var (
		target string
		err    error
	)
	if opts.File != "" {
		target, err = FindSpecificLog(env, spec, opts.File)
		if err != nil {
			logfmt.Error(stderr, "dialtone logs: %v", err)
			return 1
		}
		if target == "" {
			logfmt.Error(stderr, "dialtone logs: file %q not found in %s log locations", opts.File, spec.Name)
			return 1
		}
	} else {
		target, err = FindNewestLog(env, spec)
		if err != nil {
			logfmt.Error(stderr, "dialtone logs: %v", err)
			return 1
		}
		if target == "" {
			if IsAppInstalled(env, spec) {
				logfmt.Info(stdout, "%s: installed, but no log files found", spec.Name)
			} else {
				logfmt.Info(stdout, "%s: not installed or no logs found", spec.Name)
			}
			return 0
		}
	}

	if !IsPathSafe(target) {
		logfmt.Error(stderr, "dialtone logs: refusing to read %q (matched never-read policy)", target)
		return 1
	}

	if opts.Follow {
		followCtx := ctx
		var cancel context.CancelFunc
		if opts.Timeout > 0 {
			followCtx, cancel = context.WithTimeout(ctx, opts.Timeout)
			defer cancel()
		}
		if err := FollowFile(followCtx, target, opts.Lines, spec.Format, stdout); err != nil {
			logfmt.Error(stderr, "dialtone logs: follow %s: %v", target, err)
			return 1
		}
		return 0
	}

	redactor := NewLineRedactor()
	if err := emitTailedLines(target, opts.Lines, spec.Format, redactor, stdout); err != nil {
		logfmt.Error(stderr, "dialtone logs: read %s: %v", target, err)
		return 1
	}
	return 0
}

func runList(env Env, stdout io.Writer) int {
	for _, spec := range Apps {
		aliasNote := ""
		if len(spec.Aliases) > 0 {
			aliasNote = fmt.Sprintf(" (aliases: %s)", strings.Join(spec.Aliases, ", "))
		}
		candidates := ResolvedCandidatePaths(env, &spec)
		newest, _ := FindNewestLog(env, &spec)
		newestDisplay := "not found"
		if newest != "" {
			newestDisplay = newest
		} else if IsAppInstalled(env, &spec) {
			newestDisplay = "not found (installed, no log files)"
		}
		_, _ = fmt.Fprintf(stdout, "%s%s\n", spec.Name, aliasNote)
		_, _ = fmt.Fprintf(stdout, "  paths:  %s\n", strings.Join(candidates, ", "))
		_, _ = fmt.Fprintf(stdout, "  newest: %s\n", newestDisplay)
	}
	return 0
}

func validateNodeName(node string) error {
	if node == "" {
		return fmt.Errorf("--node must not be empty")
	}
	if strings.ContainsAny(node, " \t\r\n;|&$`<>\"'\\/") {
		return fmt.Errorf("invalid node name %q", node)
	}
	return nil
}

func runRemoteNode(ctx context.Context, env Env, opts Options, stdout, stderr io.Writer) int {
	if err := validateNodeName(opts.Node); err != nil {
		logfmt.Error(stderr, "dialtone logs: %v", err)
		return 2
	}
	if !opts.List {
		if opts.App == "" {
			logfmt.Error(stderr, "dialtone logs: missing <app> name (or pass --list); valid apps: %s", strings.Join(ValidAppNames(), ", "))
			return 2
		}
		if _, ok := ResolveApp(opts.App); !ok {
			logfmt.Error(stderr, "dialtone logs: unknown app %q; valid apps: %s (aliases: %s)", opts.App, strings.Join(ValidAppNames(), ", "), strings.Join(ValidAppAliases(), ", "))
			return 2
		}
	}
	if opts.File != "" {
		if err := ValidateFileFlag(opts.File); err != nil {
			logfmt.Error(stderr, "dialtone logs: %v", err)
			return 1
		}
	}

	remoteSubArgs := []string{"logs"}
	if opts.List {
		remoteSubArgs = append(remoteSubArgs, "--list")
	} else {
		remoteSubArgs = append(remoteSubArgs, opts.App)
		remoteSubArgs = append(remoteSubArgs, "-n", strconv.Itoa(opts.Lines))
		if opts.Follow {
			remoteSubArgs = append(remoteSubArgs, "--follow")
		} else if opts.NoFollow {
			remoteSubArgs = append(remoteSubArgs, "--no-follow")
		}
		if opts.Timeout > 0 {
			remoteSubArgs = append(remoteSubArgs, "--timeout", opts.Timeout.String())
		}
		if opts.File != "" {
			remoteSubArgs = append(remoteSubArgs, "--file", opts.File)
		}
	}
	targetOS := lookupPeerOS(ctx, env, opts, opts.Node)
	remoteCmd := BuildRemoteDialtoneCommand(targetOS, remoteSubArgs)

	execArgs := []string{"exec", "--node", opts.Node}
	if opts.Follow {
		if opts.Timeout > 0 {
			execTimeout := opts.Timeout + 15*time.Second
			execArgs = append(execArgs, "--timeout", fmt.Sprintf("%ds", int(execTimeout.Seconds())+1))
		} else {
			execArgs = append(execArgs, "--timeout", "10m")
		}
	}
	execArgs = append(execArgs, "--", remoteCmd)

	dialtoneBin := opts.DialtoneBin
	if dialtoneBin == "" {
		dialtoneBin = resolveDialtoneBinary()
	}

	runner := opts.ExecRunner
	if runner == nil {
		runner = defaultExecRunner
	}

	if err := runner(ctx, dialtoneBin, execArgs, stdout, stderr); err != nil {
		logfmt.Error(stderr, "dialtone logs: remote node %q failed: %v", opts.Node, err)
		return 1
	}
	return 0
}

func resolveDialtoneBinary() string {
	if home, err := os.UserHomeDir(); err == nil && home != "" {
		name := "dialtone"
		if runtime.GOOS == "windows" {
			name = "dialtone.exe"
		}
		candidate := filepath.Join(home, ".dialtone", "bin", name)
		if info, err := os.Stat(candidate); err == nil && !info.IsDir() {
			return candidate
		}
	}
	if bin, err := exec.LookPath("dialtone"); err == nil {
		return bin
	}
	return "dialtone"
}

func defaultExecRunner(ctx context.Context, dialtoneBin string, args []string, stdout, stderr io.Writer) error {
	cmd := exec.CommandContext(ctx, dialtoneBin, args...)
	cmd.Stdout = stdout
	cmd.Stderr = stderr
	return cmd.Run()
}
