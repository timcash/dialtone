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
)

// DefaultLines is the default number of lines printed by dialtone logs.
const DefaultLines = 50

// Options holds parsed arguments for dialtone logs.
type Options struct {
	Command     string // "", "capture", "query", "fetch", "index", "test", "doctor"
	App         string
	Lines       int
	Follow      bool
	File        string
	Node        string
	List        bool
	Help        bool
	Timeout     time.Duration
	Capture     CaptureOptions
	Query       QueryOptions
	Fetch       FetchOptions
	Index       IndexOptions
	SelfTest    SelfTestOptions
	IndexDir    string
	HostName    string
	DialtoneBin string
	BlobClient  BlobClient
	NowFunc     func() time.Time
	ExecRunner  func(ctx context.Context, dialtoneBin string, args []string, stdout, stderr io.Writer) error
}

const logsUsageText = `Usage:
  dialtone logs <app> [-n 50] [--follow] [--timeout <secs>] [--file <name>] [--node <name>]
  dialtone logs --list [--node <name>]
  dialtone logs capture [--apps all|a,b] [-n 200] [--dry-run] [--every 15m] [--json]
  dialtone logs query [--host h] [--provider p] [--model m] [--app a] [--since 2h|RFC3339] [--sort time|host|app|provider|model] [--desc] [--limit N] [--json]
  dialtone logs fetch <sha256-or-ticket>
  dialtone logs index publish [--json]
  dialtone logs index import <ticket> [--json]
  dialtone logs index sync --node <peer> [--json]
  dialtone logs test [--json] [--offline]
  dialtone logs doctor [--json]

Options:
  -n, --lines <N>     Number of recent lines to print (default: 50; capture default: 200)
  -f, --follow        Stream newly appended lines until interrupted or --timeout
  --timeout <secs>    Stop --follow after N seconds (or Go duration like 5s)
  --file <name>       Read a specific log file by base name (or task id for dialtone-agent)
  --node <name>       Run dialtone logs on a remote mesh node via dialtone exec
  --list              List all supported apps, candidate paths, and newest log file
  --apps <list>       (capture) Comma-separated apps or "all" (default: all)
  --dry-run           (capture) Snapshot and redact without writing files or sharing blobs
  --every <duration>  (capture) Run capture repeatedly on an interval (e.g. 15m)
  --host <name>       (query/capture/index) Filter by or override host/node name
  --provider <name>   (query) Filter by provider (anthropic, openai, x, google, dialtone)
  --model <name>      (query) Filter by model substring
  --app <name>        (query) Filter by app name or alias
  --since <when>      (query) Filter chunks newer than duration (e.g. 2h) or RFC3339
  --sort <field>      (query) Sort by time, host, app, provider, or model (default: time)
  --desc              (query) Reverse sort order (descending)
  --limit <N>         (query) Maximum number of rows to print
  --json              (capture/query/index) Emit machine-readable JSON output
  -h, --help          Show this help text
`

// ParseArgs parses dialtone logs arguments regardless of flag/positional ordering.
func ParseArgs(args []string) (Options, error) {
	opts := Options{
		Lines: DefaultLines,
	}

	if len(args) > 0 {
		switch strings.ToLower(strings.TrimSpace(args[0])) {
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
		case arg == "--host":
			if i+1 >= len(args) {
				return opts, fmt.Errorf("flag --host requires a value")
			}
			i++
			opts.Query.Host = strings.TrimSpace(args[i])
		case strings.HasPrefix(arg, "--host="):
			opts.Query.Host = strings.TrimSpace(strings.TrimPrefix(arg, "--host="))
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
		_, _ = io.WriteString(stdout, logsUsageText)
		_, _ = fmt.Fprintf(stdout, "\nApps:\n  %s\n", strings.Join(ValidAppNames(), ", "))
		return 0
	}

	switch opts.Command {
	case "capture":
		return runCapture(ctx, env, opts, stdout, stderr)
	case "query":
		return runQuery(env, opts, stdout, stderr)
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
		return runRemoteNode(ctx, opts, stdout, stderr)
	}

	if opts.List {
		return runList(env, stdout)
	}

	if opts.App == "" {
		_, _ = fmt.Fprintf(stderr, "dialtone logs: missing <app> name (or pass --list)\nValid apps: %s\n", strings.Join(ValidAppNames(), ", "))
		return 2
	}

	spec, ok := ResolveApp(opts.App)
	if !ok {
		_, _ = fmt.Fprintf(stderr, "dialtone logs: unknown app %q\nValid apps: %s (aliases: %s)\n", opts.App, strings.Join(ValidAppNames(), ", "), strings.Join(ValidAppAliases(), ", "))
		return 2
	}

	var (
		target string
		err    error
	)
	if opts.File != "" {
		target, err = FindSpecificLog(env, spec, opts.File)
		if err != nil {
			_, _ = fmt.Fprintf(stderr, "dialtone logs: %v\n", err)
			return 1
		}
		if target == "" {
			_, _ = fmt.Fprintf(stderr, "dialtone logs: file %q not found in %s log locations\n", opts.File, spec.Name)
			return 1
		}
	} else {
		target, err = FindNewestLog(env, spec)
		if err != nil {
			_, _ = fmt.Fprintf(stderr, "dialtone logs: %v\n", err)
			return 1
		}
		if target == "" {
			if IsAppInstalled(env, spec) {
				_, _ = fmt.Fprintf(stdout, "%s: installed, but no log files found\n", spec.Name)
			} else {
				_, _ = fmt.Fprintf(stdout, "%s: not installed or no logs found\n", spec.Name)
			}
			return 0
		}
	}

	if !IsPathSafe(target) {
		_, _ = fmt.Fprintf(stderr, "dialtone logs: refusing to read %q (matched never-read policy)\n", target)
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
			_, _ = fmt.Fprintf(stderr, "dialtone logs: follow %s: %v\n", target, err)
			return 1
		}
		return 0
	}

	redactor := NewLineRedactor()
	if err := emitTailedLines(target, opts.Lines, spec.Format, redactor, stdout); err != nil {
		_, _ = fmt.Fprintf(stderr, "dialtone logs: read %s: %v\n", target, err)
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

func runRemoteNode(ctx context.Context, opts Options, stdout, stderr io.Writer) int {
	if err := validateNodeName(opts.Node); err != nil {
		_, _ = fmt.Fprintf(stderr, "dialtone logs: %v\n", err)
		return 2
	}
	if !opts.List {
		if opts.App == "" {
			_, _ = fmt.Fprintf(stderr, "dialtone logs: missing <app> name (or pass --list)\nValid apps: %s\n", strings.Join(ValidAppNames(), ", "))
			return 2
		}
		if _, ok := ResolveApp(opts.App); !ok {
			_, _ = fmt.Fprintf(stderr, "dialtone logs: unknown app %q\nValid apps: %s (aliases: %s)\n", opts.App, strings.Join(ValidAppNames(), ", "), strings.Join(ValidAppAliases(), ", "))
			return 2
		}
	}
	if opts.File != "" {
		if err := ValidateFileFlag(opts.File); err != nil {
			_, _ = fmt.Fprintf(stderr, "dialtone logs: %v\n", err)
			return 1
		}
	}

	remoteParts := []string{"dialtone", "logs"}
	if opts.List {
		remoteParts = append(remoteParts, "--list")
	} else {
		remoteParts = append(remoteParts, opts.App)
		remoteParts = append(remoteParts, "-n", strconv.Itoa(opts.Lines))
		if opts.Follow {
			remoteParts = append(remoteParts, "--follow")
		}
		if opts.Timeout > 0 {
			remoteParts = append(remoteParts, "--timeout", opts.Timeout.String())
		}
		if opts.File != "" {
			remoteParts = append(remoteParts, "--file", opts.File)
		}
	}
	remoteCmd := strings.Join(remoteParts, " ")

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
		_, _ = fmt.Fprintf(stderr, "dialtone logs: remote node %q failed: %v\n", opts.Node, err)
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
