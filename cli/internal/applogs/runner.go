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
	App         string
	Lines       int
	Follow      bool
	File        string
	Node        string
	List        bool
	Help        bool
	Timeout     time.Duration
	DialtoneBin string
	ExecRunner  func(ctx context.Context, dialtoneBin string, args []string, stdout, stderr io.Writer) error
}

const logsUsageText = `Usage:
  dialtone logs <app> [-n 50] [--follow] [--timeout <secs>] [--file <name>] [--node <name>]
  dialtone logs --list [--node <name>]

Options:
  -n, --lines <N>     Number of recent lines to print (default: 50)
  -f, --follow        Stream newly appended lines until interrupted or --timeout
  --timeout <secs>    Stop --follow after N seconds (or Go duration like 5s)
  --file <name>       Read a specific log file by base name (or task id for dialtone-agent)
  --node <name>       Run dialtone logs on a remote mesh node via dialtone exec
  --list              List all supported apps, candidate paths, and newest log file
  -h, --help          Show this help text
`

// ParseArgs parses dialtone logs arguments regardless of flag/positional ordering.
func ParseArgs(args []string) (Options, error) {
	opts := Options{
		Lines: DefaultLines,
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
