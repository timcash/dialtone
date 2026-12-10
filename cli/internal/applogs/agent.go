package applogs

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/timcash/dialtone/cli/internal/logfmt"
)

const (
	// DefaultAgentWindow is the default lookback window for `dialtone logs agent`.
	DefaultAgentWindow = "30s"
	// DefaultAgentLinesPerSource caps how many recent lines are emitted per app per node.
	DefaultAgentLinesPerSource = 50
	// DefaultAgentNodeTimeout is the default per-node remote exec timeout.
	DefaultAgentNodeTimeout = 15 * time.Second
	// maxAgentFilesPerApp caps how many newest files are inspected per app on a node.
	maxAgentFilesPerApp = 20
	// lineTimeRuleDoc documents the line timestamp rule emitted in JSON and help output.
	lineTimeRuleDoc = "parsed line timestamp (UTC) when present, otherwise file mtime (UTC)"
)

// AgentOptions holds parsed arguments for `dialtone logs agent`.
type AgentOptions struct {
	Since          string
	Nodes          []string
	Apps           []string
	Grep           string
	IgnoreCase     bool
	Lines          int
	Timeout        time.Duration
	FollowTimeout  time.Duration
	JSON           bool
	LocalOnly      bool
	Follow         bool
	FollowExplicit bool
	NoFollow       bool
}

// AgentNodeStatus reports the reachability and collection outcome for one mesh node.
type AgentNodeStatus struct {
	Node       string `json:"node"`
	Local      bool   `json:"local"`
	OS         string `json:"os,omitempty"`
	Status     string `json:"status"` // "ok" or "unreachable"
	Lines      int    `json:"lines"`
	DurationMS int64  `json:"duration_ms"`
	Error      string `json:"error,omitempty"`
}

// AgentReport is the structured output of `dialtone logs agent --json`.
type AgentReport struct {
	Since        string            `json:"since"`
	Cutoff       string            `json:"cutoff"`
	GeneratedAt  string            `json:"generated_at"`
	LineTimeRule string            `json:"line_time_rule"`
	Nodes        []AgentNodeStatus `json:"nodes"`
	Lines        []LogLineMatch    `json:"lines"`
}

func resolveAgentSpecs(requested []string) ([]*AppSpec, error) {
	if len(requested) == 0 {
		names := AgentAppNames()
		out := make([]*AppSpec, 0, len(names))
		for _, name := range names {
			if spec, ok := ResolveApp(name); ok {
				out = append(out, spec)
			}
		}
		return out, nil
	}
	seen := map[string]bool{}
	var out []*AppSpec
	for _, raw := range requested {
		for _, part := range strings.Split(raw, ",") {
			name := strings.TrimSpace(part)
			if name == "" {
				continue
			}
			spec, ok := ResolveApp(name)
			if !ok {
				return nil, fmt.Errorf("unknown app %q in --app (valid agent apps: %s)", name, strings.Join(AgentAppNames(), ", "))
			}
			if !seen[spec.Name] {
				seen[spec.Name] = true
				out = append(out, spec)
			}
		}
	}
	if len(out) == 0 {
		return nil, fmt.Errorf("--app did not specify any valid apps")
	}
	return out, nil
}

func expandNodeFlags(rawNodes []string) ([]string, error) {
	seen := map[string]bool{}
	var out []string
	for _, raw := range rawNodes {
		for _, part := range strings.Split(raw, ",") {
			name := strings.TrimSpace(part)
			if name == "" {
				continue
			}
			if err := validateNodeName(name); err != nil {
				return nil, err
			}
			key := strings.ToLower(name)
			if !seen[key] {
				seen[key] = true
				out = append(out, name)
			}
		}
	}
	return out, nil
}

func runAgent(ctx context.Context, env Env, opts Options, stdout, stderr io.Writer) int {
	now := resolveNow(opts)
	sinceRaw := strings.TrimSpace(opts.Agent.Since)
	if sinceRaw == "" {
		sinceRaw = DefaultAgentWindow
	}
	cutoff, err := ParseTimeBound(sinceRaw, now, "--since")
	if err != nil {
		logfmt.Error(stderr, "dialtone logs agent: %v", err)
		return 2
	}

	specs, err := resolveAgentSpecs(opts.Agent.Apps)
	if err != nil {
		logfmt.Error(stderr, "dialtone logs agent: %v", err)
		return 2
	}

	perSourceCap := opts.Agent.Lines
	if perSourceCap <= 0 {
		perSourceCap = DefaultAgentLinesPerSource
	}

	nodeTimeout := opts.Agent.Timeout
	if nodeTimeout <= 0 {
		nodeTimeout = DefaultAgentNodeTimeout
	}

	explicitNodes, err := expandNodeFlags(opts.Agent.Nodes)
	if err != nil {
		logfmt.Error(stderr, "dialtone logs agent: %v", err)
		return 2
	}

	localName := resolveHost(env, opts)
	var targets []MeshNode

	if opts.Agent.LocalOnly {
		targets = []MeshNode{{Name: localName, OS: env.GOOS, Local: true}}
	} else if len(explicitNodes) > 0 {
		knownOS := map[string]string{}
		if opts.PeerOS != nil {
			for k, v := range opts.PeerOS {
				knownOS[strings.ToLower(strings.TrimSpace(k))] = strings.ToLower(strings.TrimSpace(v))
			}
		}
		if opts.DiscoverNodes != nil || opts.ExecRunner == nil {
			if discovered, selfName, derr := DiscoverMeshNodes(ctx, env, opts); derr == nil {
				if selfName != "" {
					localName = selfName
				}
				for _, n := range discovered {
					if n.OS != "" {
						knownOS[strings.ToLower(n.Name)] = strings.ToLower(n.OS)
					}
				}
			}
		}
		for _, name := range explicitNodes {
			isLocal := strings.EqualFold(name, "local") || strings.EqualFold(name, "self") || strings.EqualFold(name, localName)
			nodeName := name
			nodeOS := knownOS[strings.ToLower(name)]
			if isLocal {
				if localName != "" {
					nodeName = localName
				}
				if nodeOS == "" {
					nodeOS = env.GOOS
				}
			}
			targets = append(targets, MeshNode{
				Name:  nodeName,
				OS:    nodeOS,
				Local: isLocal,
			})
		}
	} else {
		discovered, selfName, derr := DiscoverMeshNodes(ctx, env, opts)
		if selfName != "" {
			localName = selfName
		}
		if derr != nil || len(discovered) == 0 {
			targets = []MeshNode{{Name: localName, OS: env.GOOS, Local: true}}
		} else {
			targets = discovered
		}
	}

	runCtx := ctx
	var cancelFollow context.CancelFunc
	if opts.Agent.Follow && opts.Agent.FollowTimeout > 0 {
		runCtx, cancelFollow = context.WithTimeout(ctx, opts.Agent.FollowTimeout)
		defer cancelFollow()
	}

	streamLive := !opts.Agent.JSON || opts.Agent.Follow
	var emitMu sync.Mutex
	seenLines := map[string]bool{}
	emittedCount := 0
	lineKey := func(m LogLineMatch) string {
		return m.Node + "|" + m.App + "|" + m.File + "|" + m.Timestamp + "|" + m.Text
	}
	emitMatch := func(m LogLineMatch) {
		k := lineKey(m)
		emitMu.Lock()
		defer emitMu.Unlock()
		if seenLines[k] {
			return
		}
		seenLines[k] = true
		emittedCount++
		if opts.Agent.JSON {
			if b, err := json.Marshal(m); err == nil {
				_, _ = stdout.Write(append(b, '\n'))
			}
		} else {
			logfmt.Info(stdout, "[%s/%s] %s %s", m.Node, m.App, m.Timestamp, trimLeadingDuplicateTS(m.Timestamp, m.Text))
		}
	}

	type nodeResult struct {
		status AgentNodeStatus
		lines  []LogLineMatch
	}
	results := make([]nodeResult, len(targets))
	hasLocal := false
	for _, t := range targets {
		if t.Local {
			hasLocal = true
			break
		}
	}

	var wg sync.WaitGroup
	for i, target := range targets {
		wg.Add(1)
		go func(idx int, node MeshNode) {
			defer wg.Done()
			started := time.Now()
			if node.Local {
				lines := collectLocalAgentLines(env, opts, node.Name, specs, cutoff, perSourceCap)
				sortLineMatches(lines, "time", false)
				if streamLive {
					for _, m := range lines {
						emitMatch(m)
					}
				}
				results[idx] = nodeResult{
					status: AgentNodeStatus{
						Node:       node.Name,
						Local:      true,
						OS:         node.OS,
						Status:     "ok",
						Lines:      len(lines),
						DurationMS: time.Since(started).Milliseconds(),
					},
					lines: lines,
				}
				return
			}

			lines, rerr := collectRemoteAgentLines(runCtx, opts, node, sinceRaw, specs, perSourceCap, nodeTimeout)
			dur := time.Since(started).Milliseconds()
			if rerr != nil {
				results[idx] = nodeResult{
					status: AgentNodeStatus{
						Node:       node.Name,
						Local:      false,
						OS:         node.OS,
						Status:     "unreachable",
						Lines:      0,
						DurationMS: dur,
						Error:      rerr.Error(),
					},
				}
				return
			}
			sortLineMatches(lines, "time", false)
			if streamLive {
				for _, m := range lines {
					emitMatch(m)
				}
			}
			results[idx] = nodeResult{
				status: AgentNodeStatus{
					Node:       node.Name,
					Local:      false,
					OS:         node.OS,
					Status:     "ok",
					Lines:      len(lines),
					DurationMS: dur,
				},
				lines: lines,
			}
		}(i, target)
	}

	// In follow mode, poll local sources concurrently while any slow remote peers finish
	// so newly appended local lines stream within <100ms without blocking on slow peers.
	var localFollowWG sync.WaitGroup
	if opts.Agent.Follow && hasLocal {
		localFollowWG.Add(1)
		go func() {
			defer localFollowWG.Done()
			ticker := time.NewTicker(50 * time.Millisecond)
			defer ticker.Stop()
			for {
				select {
				case <-runCtx.Done():
					return
				case <-ticker.C:
					lines := collectLocalAgentLines(env, opts, localName, specs, cutoff, perSourceCap)
					sortLineMatches(lines, "time", false)
					for _, m := range lines {
						emitMatch(m)
					}
				}
			}
		}()
	}

	wg.Wait()

	report := AgentReport{
		Since:        sinceRaw,
		Cutoff:       cutoff.UTC().Format(time.RFC3339),
		GeneratedAt:  now.UTC().Format(time.RFC3339),
		LineTimeRule: lineTimeRuleDoc,
		Nodes:        make([]AgentNodeStatus, 0, len(results)),
		Lines:        []LogLineMatch{},
	}
	for _, r := range results {
		report.Nodes = append(report.Nodes, r.status)
		report.Lines = append(report.Lines, r.lines...)
	}

	sort.Slice(report.Nodes, func(i, j int) bool {
		if report.Nodes[i].Local != report.Nodes[j].Local {
			return report.Nodes[i].Local
		}
		return strings.ToLower(report.Nodes[i].Node) < strings.ToLower(report.Nodes[j].Node)
	})
	sortLineMatches(report.Lines, "time", false)

	if opts.Agent.JSON && !opts.Agent.Follow {
		enc := json.NewEncoder(stdout)
		enc.SetIndent("", "  ")
		if err := enc.Encode(report); err != nil {
			logfmt.Error(stderr, "dialtone logs agent: encode json: %v", err)
			return 1
		}
		return 0
	}

	emitMu.Lock()
	if !opts.Agent.JSON {
		if emittedCount == 0 {
			logfmt.Info(stdout, "No agent log lines found since %s.", sinceRaw)
		}
		var reached []string
		var unreachable []string
		for _, n := range report.Nodes {
			if n.Status == "ok" {
				reached = append(reached, n.Node)
			} else {
				reason := n.Error
				if reason == "" {
					reason = "unreachable"
				}
				unreachable = append(unreachable, fmt.Sprintf("%s (%s)", n.Node, reason))
			}
		}
		if len(reached) > 0 {
			logfmt.Info(stdout, "Nodes reached (%d): %s", len(reached), strings.Join(reached, ", "))
		} else {
			logfmt.Info(stdout, "Nodes reached (0): none")
		}
		if len(unreachable) > 0 {
			logfmt.Info(stdout, "Nodes unreachable (%d): %s", len(unreachable), strings.Join(unreachable, ", "))
		} else {
			logfmt.Info(stdout, "Nodes unreachable (0): none")
		}
	}
	emitMu.Unlock()

	if opts.Agent.Follow {
		if hasLocal {
			localFollowWG.Wait()
		} else {
			<-runCtx.Done()
		}
	}
	return 0
}

func collectLocalAgentLines(
	env Env,
	opts Options,
	nodeName string,
	specs []*AppSpec,
	cutoff time.Time,
	perSourceCap int,
) []LogLineMatch {
	grepNeedle := opts.Agent.Grep
	grepLower := strings.ToLower(grepNeedle)
	ignoreCase := opts.Agent.IgnoreCase

	matchGrep := func(line string) bool {
		if grepNeedle == "" {
			return true
		}
		if ignoreCase {
			return strings.Contains(strings.ToLower(line), grepLower)
		}
		return strings.Contains(line, grepNeedle)
	}

	// Only skip obviously ancient files by mtime when using the real wall clock,
	// so hermetic tests with fixed NowFunc are never affected by test file mtime.
	useMtimePreFilter := opts.NowFunc == nil
	mtimeGraceCutoff := cutoff.Add(-5 * time.Minute)

	fetchLines := perSourceCap * 4
	if fetchLines < 400 {
		fetchLines = 400
	}

	var all []LogLineMatch
	for _, spec := range specs {
		candidates := DiscoverLogs(env, spec, false)
		var appMatches []LogLineMatch
		inspected := 0

		for _, cand := range candidates {
			if inspected >= maxAgentFilesPerApp {
				break
			}
			if useMtimePreFilter && cand.modTime.Before(mtimeGraceCutoff) {
				// Candidates are sorted newest-first, so remaining files are even older.
				break
			}
			inspected++

			rawLines, err := TailLines(cand.path, fetchLines)
			if err != nil || len(rawLines) == 0 {
				continue
			}

			isClaudeJSONL := spec.Format == FormatClaudeJSONL && strings.EqualFold(fileExt(cand.path), ".jsonl")
			redactor := NewLineRedactor()
			displayFile := displayFileNameForSpec(spec.Name, cand.path)
			runID := ""
			if spec.Name == "dialtone-agent" {
				runID = ExtractAgentRunID(cand.path)
			}

			for idx, raw := range rawLines {
				var clean string
				var emit bool
				if isClaudeJSONL {
					if summary, ok := FormatClaudeJSONLLine(raw); ok {
						clean, emit = redactor.RedactLine(summary)
					}
				} else {
					clean, emit = redactor.RedactLine(raw)
				}
				if !emit || strings.TrimSpace(clean) == "" {
					continue
				}
				lineTime, timeSource := resolveLineTime(clean, cand.modTime)
				if lineTime.Before(cutoff) {
					continue
				}
				if !matchGrep(clean) {
					continue
				}
				appMatches = append(appMatches, LogLineMatch{
					Node:       nodeName,
					App:        spec.Name,
					Provider:   ProviderForApp(spec.Name),
					File:       displayFile,
					LineNumber: idx + 1,
					Timestamp:  lineTime.UTC().Format(time.RFC3339),
					TimeSource: timeSource,
					RunID:      runID,
					Source:     "live",
					Text:       clean,
				})
			}
		}

		// Sort this app's lines chronologically and keep the most recent perSourceCap lines.
		sortLineMatches(appMatches, "time", false)
		if perSourceCap > 0 && len(appMatches) > perSourceCap {
			appMatches = appMatches[len(appMatches)-perSourceCap:]
		}
		all = append(all, appMatches...)
	}
	return all
}

func collectRemoteAgentLines(
	ctx context.Context,
	opts Options,
	node MeshNode,
	sinceRaw string,
	specs []*AppSpec,
	perSourceCap int,
	timeout time.Duration,
) ([]LogLineMatch, error) {
	nodeCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	subArgs := []string{"logs", "agent", "--local", "--no-follow", "--since", sinceRaw, "-n", strconv.Itoa(perSourceCap), "--json"}
	if len(opts.Agent.Apps) > 0 {
		names := make([]string, len(specs))
		for i, s := range specs {
			names[i] = s.Name
		}
		subArgs = append(subArgs, "--app", strings.Join(names, ","))
	}
	if opts.Agent.Grep != "" {
		subArgs = append(subArgs, "--grep", opts.Agent.Grep)
	}
	if opts.Agent.IgnoreCase {
		subArgs = append(subArgs, "-i")
	}

	remoteCmd := BuildRemoteDialtoneCommand(node.OS, subArgs)
	timeoutSecs := int(timeout.Seconds())
	if timeoutSecs < 1 {
		timeoutSecs = 1
	}
	execArgs := []string{"exec", "--node", node.Name, "--timeout", fmt.Sprintf("%ds", timeoutSecs), "--", remoteCmd}

	dialtoneBin := opts.DialtoneBin
	if dialtoneBin == "" {
		dialtoneBin = resolveDialtoneBinary()
	}
	runner := opts.ExecRunner
	if runner == nil {
		runner = defaultExecRunner
	}

	var stdout, stderr bytes.Buffer
	err := runner(nodeCtx, dialtoneBin, execArgs, &stdout, &stderr)
	if err != nil {
		return nil, fmt.Errorf("%s", summarizeRemoteAgentError(nodeCtx, err, stdout.String(), stderr.String()))
	}

	payload := extractJSONObject(stdout.String())
	if payload == "" {
		return nil, fmt.Errorf("empty or non-JSON response from remote logs plugin")
	}
	var remoteReport AgentReport
	if err := json.Unmarshal([]byte(payload), &remoteReport); err != nil {
		return nil, fmt.Errorf("invalid JSON response: %s", truncateReason(err.Error(), 90))
	}

	// Re-apply redaction on received lines as defense-in-depth and normalize node label.
	redactor := NewLineRedactor()
	out := make([]LogLineMatch, 0, len(remoteReport.Lines))
	for _, m := range remoteReport.Lines {
		clean, emit := redactor.RedactLine(m.Text)
		if !emit {
			continue
		}
		m.Text = clean
		if strings.TrimSpace(m.Node) == "" {
			m.Node = node.Name
		}
		out = append(out, m)
	}
	return out, nil
}

func summarizeRemoteAgentError(ctx context.Context, runErr error, stdout, stderr string) string {
	combined := strings.TrimSpace(stderr)
	if combined == "" {
		combined = strings.TrimSpace(stdout)
	}
	lower := strings.ToLower(combined)

	if ctx.Err() == context.DeadlineExceeded || strings.Contains(lower, "timed out") || strings.Contains(lower, "deadline exceeded") {
		return "timed out"
	}
	if strings.Contains(lower, `unknown app "agent"`) ||
		strings.Contains(lower, "unknown app 'agent'") ||
		strings.Contains(lower, `unknown flag "--local"`) ||
		strings.Contains(lower, "unknown flag '--local'") {
		return "remote logs plugin needs upgrade (missing 'agent' subcommand)"
	}
	if strings.Contains(lower, "unknown command 'logs'") || strings.Contains(lower, `unknown command "logs"`) {
		return "logs plugin not installed on node"
	}
	if strings.Contains(lower, "not recognized") || strings.Contains(lower, "command not found") {
		return "dialtone binary not found on remote node"
	}

	for _, line := range strings.Split(combined, "\n") {
		line = strings.TrimSpace(line)
		if line != "" {
			return truncateReason(RedactText(line), 120)
		}
	}
	if runErr != nil {
		return truncateReason(RedactText(runErr.Error()), 120)
	}
	return "unreachable"
}

func truncateReason(s string, max int) string {
	s = strings.Join(strings.Fields(s), " ")
	if len(s) <= max || max <= 3 {
		return s
	}
	return s[:max-3] + "..."
}

func trimLeadingDuplicateTS(ts, text string) string {
	trimmed := strings.TrimSpace(text)
	if ts != "" && strings.HasPrefix(trimmed, ts) {
		rest := strings.TrimSpace(trimmed[len(ts):])
		if rest != "" {
			return rest
		}
	}
	return trimmed
}
