package applogs

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"time"

	"github.com/timcash/dialtone/cli/internal/logfmt"
)

// DiscoverOptions holds parsed arguments for `dialtone logs discover` and `dialtone logs inventory`.
type DiscoverOptions struct {
	Node      string
	Nodes     []string
	All       bool
	LocalOnly bool
	Category  string // "all", "ai", "os", "cli", "desktop"
	Timeout   time.Duration
	JSON      bool
}

// StoreOptions holds parsed arguments for `dialtone logs store`.
type StoreOptions struct {
	Since          string
	Nodes          []string
	Apps           []string
	Grep           string
	IgnoreCase     bool
	Lines          int
	Timeout        time.Duration
	FollowTimeout  time.Duration
	IncludeOS      bool
	LocalOnly      bool
	DryRun         bool
	JSON           bool
	Follow         bool
	FollowExplicit bool
	NoFollow       bool
}

// DiscoveredSource summarizes one indexed log source on a host without copying log contents.
type DiscoveredSource struct {
	App          string   `json:"app"`
	Aliases      []string `json:"aliases,omitempty"`
	Category     string   `json:"category"`
	Provider     string   `json:"provider"`
	Installed    bool     `json:"installed"`
	FileCount    int      `json:"file_count"`
	Location     string   `json:"location,omitempty"`
	NewestFile   string   `json:"newest_file,omitempty"`
	LastModified string   `json:"last_modified,omitempty"`
	DynamicPaths []string `json:"dynamic_paths,omitempty"`
}

// DiscoverReport is the structured output of `dialtone logs discover --json`.
type DiscoverReport struct {
	Schema      string             `json:"schema"`
	Host        string             `json:"host"`
	OS          string             `json:"os"`
	Category    string             `json:"category"`
	GeneratedAt string             `json:"generated_at"`
	Sources     []DiscoveredSource `json:"sources"`
}

// FleetDiscoverNode summarizes read-only log discovery for one mesh host.
type FleetDiscoverNode struct {
	Node       string             `json:"node"`
	Local      bool               `json:"local"`
	OS         string             `json:"os,omitempty"`
	Status     string             `json:"status"` // "ok" or "unreachable"
	DurationMS int64              `json:"duration_ms"`
	Error      string             `json:"error,omitempty"`
	Sources    []DiscoveredSource `json:"sources,omitempty"`
}

// FleetDiscoverReport is the structured output of `dialtone logs inventory --json`
// and `dialtone logs discover --all --json`.
type FleetDiscoverReport struct {
	Schema      string              `json:"schema"`
	Category    string              `json:"category"`
	GeneratedAt string              `json:"generated_at"`
	Nodes       []FleetDiscoverNode `json:"nodes"`
}

// StoreReport is the structured output of `dialtone logs store --json`.
type StoreReport struct {
	Schema     string            `json:"schema"`
	Since      string            `json:"since"`
	DryRun     bool              `json:"dry_run"`
	LineCount  int               `json:"line_count"`
	ByteSize   int64             `json:"byte_size"`
	SHA256     string            `json:"sha256"`
	BlobTicket string            `json:"blob_ticket,omitempty"`
	ChunkPath  string            `json:"chunk_path,omitempty"`
	Nodes      []AgentNodeStatus `json:"nodes"`
}

// EffectivePathRules combines built-in OS rules with dynamic install-location rules.
func EffectivePathRules(env Env, spec *AppSpec) []PathRule {
	base := spec.PathRulesForOS(env.GOOS)
	dyn := DynamicPathRules(env, spec)
	out := make([]PathRule, 0, len(base)+len(dyn))
	for _, r := range base {
		// Keep synthetic unit-test environments hermetic by skipping host-global
		// system directories (e.g. /var/log or C:\Windows\Logs) unless FromHost is set.
		if !env.FromHost && !strings.HasPrefix(r.Template, "~") && !strings.HasPrefix(r.Template, "%") {
			continue
		}
		out = append(out, r)
	}
	out = append(out, dyn...)
	return out
}

// DynamicPathRules discovers non-standard/custom install locations for an app using:
//  1. Generic DIALTONE_LOGS_<APP>_DIR env var
//  2. App-specific env vars (GROK_HOME, CODEX_HOME, CLAUDE_CONFIG_DIR, etc.)
//  3. XDG_CONFIG_HOME / XDG_DATA_HOME / XDG_STATE_HOME
//  4. DIALTONE_LOGS_EXTRA_ROOTS (OS path-list of custom install root directories)
//  5. Binary PATH lookup sibling logs/log directories (host mode only)
func DynamicPathRules(env Env, spec *AppSpec) []PathRule {
	if spec == nil {
		return nil
	}
	seen := map[string]bool{}
	var rules []PathRule
	addDir := func(dir string, recursive bool) {
		d := strings.TrimSpace(dir)
		if d == "" {
			return
		}
		d = filepath.Clean(d)
		if seen[d] {
			return
		}
		seen[d] = true
		rules = append(rules, PathRule{
			Template:   d,
			Recursive:  recursive,
			Extensions: defaultExts,
		})
	}

	// 1. Generic per-app override: DIALTONE_LOGS_<UPPER_SNAKE>_DIR
	envKey := "DIALTONE_LOGS_" + strings.ToUpper(strings.ReplaceAll(spec.Name, "-", "_")) + "_DIR"
	if custom := env.LookupEnv(envKey); custom != "" {
		for _, part := range filepath.SplitList(custom) {
			addDir(part, true)
		}
	}

	// 2. App-specific env vars (e.g. GROK_HOME, CODEX_HOME, CLAUDE_CONFIG_DIR)
	for _, k := range spec.EnvVars {
		val := strings.TrimSpace(env.LookupEnv(k))
		if val == "" {
			continue
		}
		addDir(val, true)
		for _, sub := range []string{"logs", "log", "sessions", "projects", "debug"} {
			cand := filepath.Join(val, sub)
			if st, err := os.Stat(cand); err == nil && st.IsDir() {
				addDir(cand, true)
			}
		}
	}

	// 3. XDG base directories (non-Windows)
	if strings.ToLower(env.GOOS) != "windows" {
		names := append([]string{spec.Name}, spec.Aliases...)
		for _, xdgKey := range []string{"XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME"} {
			base := strings.TrimSpace(env.LookupEnv(xdgKey))
			if base == "" {
				continue
			}
			for _, n := range names {
				for _, cand := range []string{
					filepath.Join(base, n, "logs"),
					filepath.Join(base, n, "log"),
					filepath.Join(base, n),
				} {
					if st, err := os.Stat(cand); err == nil && st.IsDir() {
						addDir(cand, true)
					}
				}
			}
		}
	}

	// 4. Custom extra install roots (DIALTONE_LOGS_EXTRA_ROOTS)
	if extra := strings.TrimSpace(env.LookupEnv("DIALTONE_LOGS_EXTRA_ROOTS")); extra != "" {
		names := append([]string{spec.Name}, spec.Aliases...)
		for _, root := range filepath.SplitList(extra) {
			root = strings.TrimSpace(root)
			if root == "" {
				continue
			}
			for _, n := range names {
				for _, cand := range []string{
					filepath.Join(root, n, "logs"),
					filepath.Join(root, n, "log"),
					filepath.Join(root, n),
				} {
					if st, err := os.Stat(cand); err == nil && st.IsDir() {
						addDir(cand, true)
					}
				}
			}
		}
	}

	// 5. Executable PATH lookup (only when using live host env so hermetic unit tests stay isolated)
	if env.FromHost && len(spec.Binaries) > 0 {
		for _, bin := range spec.Binaries {
			resolved, err := exec.LookPath(bin)
			if err != nil {
				continue
			}
			if realPath, err := filepath.EvalSymlinks(resolved); err == nil {
				resolved = realPath
			}
			binDir := filepath.Dir(resolved)
			parentDir := filepath.Dir(binDir)
			for _, cand := range []string{
				filepath.Join(binDir, "logs"),
				filepath.Join(parentDir, "logs"),
				filepath.Join(parentDir, "log"),
			} {
				if st, err := os.Stat(cand); err == nil && st.IsDir() {
					addDir(cand, true)
				}
			}
		}
	}

	return rules
}

func matchesDiscoverCategory(spec *AppSpec, category string) bool {
	switch strings.ToLower(strings.TrimSpace(category)) {
	case "", "all":
		return true
	case "ai":
		for _, name := range AgentAppNames() {
			if spec.Name == name {
				return true
			}
		}
		return false
	case "os", "cli", "desktop":
		return strings.EqualFold(spec.Category, category)
	default:
		return true
	}
}

func runRemoteLogsSubcommand(ctx context.Context, env Env, opts Options, node string, subArgs []string, stdout, stderr io.Writer) int {
	if err := validateNodeName(node); err != nil {
		_, _ = fmt.Fprintf(stderr, "dialtone logs: %v\n", err)
		return 2
	}
	remoteSubArgs := append([]string{"logs"}, subArgs...)
	targetOS := lookupPeerOS(ctx, env, opts, node)
	remoteCmd := BuildRemoteDialtoneCommand(targetOS, remoteSubArgs)
	execArgs := []string{"exec", "--node", node, "--", remoteCmd}

	dialtoneBin := opts.DialtoneBin
	if dialtoneBin == "" {
		dialtoneBin = resolveDialtoneBinary()
	}
	runner := opts.ExecRunner
	if runner == nil {
		runner = defaultExecRunner
	}
	if err := runner(ctx, dialtoneBin, execArgs, stdout, stderr); err != nil {
		_, _ = fmt.Fprintf(stderr, "dialtone logs: remote node %q failed: %v\n", node, err)
		return 1
	}
	return 0
}

func parentDirOfPath(p string) string {
	if p == "" {
		return ""
	}
	if strings.Contains(p, `\`) {
		idx := strings.LastIndex(p, `\`)
		if idx > 0 {
			return p[:idx+1]
		}
		return p
	}
	idx := strings.LastIndex(p, "/")
	if idx > 0 {
		return p[:idx+1]
	}
	return p
}

func buildLocalDiscoverReport(env Env, opts Options) DiscoverReport {
	now := resolveNow(opts)
	host := resolveHost(env, opts)
	cat := opts.Discover.Category
	if cat == "" {
		cat = "all"
	}

	report := DiscoverReport{
		Schema:      "dialtone.logs.discover.v1",
		Host:        host,
		OS:          env.GOOS,
		Category:    cat,
		GeneratedAt: now.Format(time.RFC3339),
		Sources:     make([]DiscoveredSource, 0, len(Apps)),
	}

	for i := range Apps {
		spec := &Apps[i]
		if !matchesDiscoverCategory(spec, cat) {
			continue
		}
		cands := DiscoverLogs(env, spec, false)
		dynRules := DynamicPathRules(env, spec)
		var dynPaths []string
		for _, r := range dynRules {
			dynPaths = append(dynPaths, r.Template)
		}
		src := DiscoveredSource{
			App:          spec.Name,
			Aliases:      spec.Aliases,
			Category:     spec.Category,
			Provider:     ProviderForApp(spec.Name),
			Installed:    len(cands) > 0 || IsAppInstalled(env, spec),
			FileCount:    len(cands),
			DynamicPaths: dynPaths,
		}
		if len(cands) > 0 {
			src.NewestFile = cands[0].path
			src.Location = parentDirOfPath(cands[0].path)
			src.LastModified = cands[0].modTime.UTC().Format(time.RFC3339)
		}
		report.Sources = append(report.Sources, src)
	}
	return report
}

func runDiscover(ctx context.Context, env Env, opts Options, stdout, stderr io.Writer) int {
	if opts.Discover.All || strings.EqualFold(strings.TrimSpace(opts.Discover.Node), "all") || len(opts.Discover.Nodes) > 0 {
		return runFleetDiscover(ctx, env, opts, stdout, stderr)
	}

	if opts.Discover.Node != "" {
		remoteArgs := []string{"discover"}
		if opts.Discover.Category != "" && opts.Discover.Category != "all" {
			remoteArgs = append(remoteArgs, "--category", opts.Discover.Category)
		}
		if opts.Discover.JSON {
			remoteArgs = append(remoteArgs, "--json")
		}
		return runRemoteLogsSubcommand(ctx, env, opts, opts.Discover.Node, remoteArgs, stdout, stderr)
	}

	report := buildLocalDiscoverReport(env, opts)

	if opts.Discover.JSON {
		enc := json.NewEncoder(stdout)
		enc.SetIndent("", "  ")
		_ = enc.Encode(report)
		return 0
	}

	_, _ = fmt.Fprintf(stdout, "host: %s (%s) category=%s (read-only index; no logs stored)\n", report.Host, report.OS, report.Category)
	for _, s := range report.Sources {
		state := "absent"
		if s.FileCount > 0 {
			state = fmt.Sprintf("%d file(s), newest=%s (%s)", s.FileCount, s.NewestFile, s.LastModified)
		} else if s.Installed {
			state = "installed (no log files yet)"
		}
		_, _ = fmt.Fprintf(stdout, "  %-16s [%-7s] %s\n", s.App, s.Category, state)
		if len(s.DynamicPaths) > 0 {
			_, _ = fmt.Fprintf(stdout, "                   dynamic: %s\n", strings.Join(s.DynamicPaths, ", "))
		}
	}
	return 0
}

func runFleetDiscover(ctx context.Context, env Env, opts Options, stdout, stderr io.Writer) int {
	cat := opts.Discover.Category
	if cat == "" {
		cat = "all"
	}
	perNodeTimeout := opts.Discover.Timeout
	if perNodeTimeout <= 0 {
		perNodeTimeout = DefaultAgentNodeTimeout
	}

	var requestedNodes []string
	if opts.Discover.Node != "" && !strings.EqualFold(strings.TrimSpace(opts.Discover.Node), "all") {
		requestedNodes = append(requestedNodes, opts.Discover.Node)
	}
	for _, raw := range opts.Discover.Nodes {
		for _, part := range strings.Split(raw, ",") {
			n := strings.TrimSpace(part)
			if n == "" || strings.EqualFold(n, "all") {
				continue
			}
			requestedNodes = append(requestedNodes, n)
		}
	}
	expanded, err := expandNodeFlags(requestedNodes)
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "dialtone logs %s: %v\n", opts.Command, err)
		return 2
	}

	var targets []MeshNode
	if opts.Discover.LocalOnly {
		targets = []MeshNode{{
			Name:  resolveHost(env, opts),
			OS:    env.GOOS,
			Local: true,
		}}
	} else {
		meshNodes, localName, _ := DiscoverMeshNodes(ctx, env, opts)
		if len(expanded) == 0 {
			targets = meshNodes
		} else {
			byLower := map[string]MeshNode{}
			for _, mn := range meshNodes {
				byLower[strings.ToLower(mn.Name)] = mn
			}
			for _, name := range expanded {
				if mn, ok := byLower[strings.ToLower(name)]; ok {
					targets = append(targets, mn)
				} else {
					targets = append(targets, MeshNode{
						Name:  name,
						Local: localName != "" && strings.EqualFold(name, localName),
					})
				}
			}
		}
	}

	sort.Slice(targets, func(i, j int) bool {
		return strings.ToLower(targets[i].Name) < strings.ToLower(targets[j].Name)
	})

	dialtoneBin := opts.DialtoneBin
	if dialtoneBin == "" {
		dialtoneBin = resolveDialtoneBinary()
	}
	runner := opts.ExecRunner
	if runner == nil {
		runner = defaultExecRunner
	}

	nodeResults := make([]FleetDiscoverNode, len(targets))
	var wg sync.WaitGroup
	for idx, target := range targets {
		wg.Add(1)
		go func(i int, mn MeshNode) {
			defer wg.Done()
			start := time.Now()
			if mn.Local {
				localOpts := opts
				localOpts.HostName = mn.Name
				rep := buildLocalDiscoverReport(env, localOpts)
				nodeResults[i] = FleetDiscoverNode{
					Node:       mn.Name,
					Local:      true,
					OS:         rep.OS,
					Status:     "ok",
					DurationMS: time.Since(start).Milliseconds(),
					Sources:    rep.Sources,
				}
				return
			}

			nodeCtx, cancel := context.WithTimeout(ctx, perNodeTimeout)
			defer cancel()
			subArgs := []string{"logs", "discover", "--category", cat, "--json"}
			remoteCmd := BuildRemoteDialtoneCommand(mn.OS, subArgs)
			execArgs := []string{"exec", "--node", mn.Name, "--", remoteCmd}

			var outBuf, errBuf bytes.Buffer
			execErr := runner(nodeCtx, dialtoneBin, execArgs, &outBuf, &errBuf)
			if execErr != nil {
				msg := strings.TrimSpace(errBuf.String())
				if msg == "" {
					msg = strings.TrimSpace(outBuf.String())
				}
				if msg == "" {
					msg = execErr.Error()
				}
				nodeResults[i] = FleetDiscoverNode{
					Node:       mn.Name,
					Local:      false,
					OS:         mn.OS,
					Status:     "unreachable",
					DurationMS: time.Since(start).Milliseconds(),
					Error:      msg,
				}
				return
			}

			raw := extractJSONObject(outBuf.String())
			if raw == "" {
				nodeResults[i] = FleetDiscoverNode{
					Node:       mn.Name,
					Local:      false,
					OS:         mn.OS,
					Status:     "unreachable",
					DurationMS: time.Since(start).Milliseconds(),
					Error:      "remote discover returned no JSON output",
				}
				return
			}
			var rep DiscoverReport
			if err := json.Unmarshal([]byte(raw), &rep); err != nil {
				nodeResults[i] = FleetDiscoverNode{
					Node:       mn.Name,
					Local:      false,
					OS:         mn.OS,
					Status:     "unreachable",
					DurationMS: time.Since(start).Milliseconds(),
					Error:      fmt.Sprintf("decode remote discover JSON: %v", err),
				}
				return
			}
			for j := range rep.Sources {
				if rep.Sources[j].Location == "" && rep.Sources[j].NewestFile != "" {
					rep.Sources[j].Location = parentDirOfPath(rep.Sources[j].NewestFile)
				}
			}
			osName := rep.OS
			if osName == "" {
				osName = mn.OS
			}
			nodeResults[i] = FleetDiscoverNode{
				Node:       mn.Name,
				Local:      false,
				OS:         osName,
				Status:     "ok",
				DurationMS: time.Since(start).Milliseconds(),
				Sources:    rep.Sources,
			}
		}(idx, target)
	}
	wg.Wait()

	fleetRep := FleetDiscoverReport{
		Schema:      "dialtone.logs.discover.fleet.v1",
		Category:    cat,
		GeneratedAt: resolveNow(opts).Format(time.RFC3339),
		Nodes:       nodeResults,
	}

	if opts.Discover.JSON {
		enc := json.NewEncoder(stdout)
		enc.SetIndent("", "  ")
		_ = enc.Encode(fleetRep)
		return 0
	}

	renderFleetDiscoverText(stdout, fleetRep)
	return 0
}

func renderFleetDiscoverText(w io.Writer, rep FleetDiscoverReport) {
	_, _ = fmt.Fprintf(w, "log inventory (category=%s, read-only; no logs pulled or stored)\n", rep.Category)

	var withLogs []FleetDiscoverNode
	var withoutLogs []FleetDiscoverNode
	var unreachable []FleetDiscoverNode

	for _, n := range rep.Nodes {
		if n.Status != "ok" {
			unreachable = append(unreachable, n)
			continue
		}
		hasFiles := false
		for _, s := range n.Sources {
			if s.FileCount > 0 {
				hasFiles = true
				break
			}
		}
		if hasFiles {
			withLogs = append(withLogs, n)
		} else {
			withoutLogs = append(withoutLogs, n)
		}
	}

	if len(withLogs) > 0 {
		_, _ = fmt.Fprintf(w, "\nHosts with logs available (%d):\n", len(withLogs))
		for _, n := range withLogs {
			osTag := n.OS
			if osTag == "" {
				osTag = "unknown"
			}
			_, _ = fmt.Fprintf(w, "\n  %s (%s)\n", n.Node, osTag)

			var active []DiscoveredSource
			var emptyInstalled []string
			for _, s := range n.Sources {
				if s.FileCount > 0 {
					active = append(active, s)
				} else if s.Installed {
					emptyInstalled = append(emptyInstalled, s.App)
				}
			}
			sort.Slice(active, func(i, j int) bool {
				if active[i].LastModified != active[j].LastModified {
					return active[i].LastModified > active[j].LastModified
				}
				return active[i].App < active[j].App
			})

			for _, s := range active {
				loc := s.Location
				if loc == "" {
					loc = parentDirOfPath(s.NewestFile)
				}
				_, _ = fmt.Fprintf(w, "    %-15s [%-7s] %5d file(s)  %-20s  %s\n",
					s.App, s.Category, s.FileCount, s.LastModified, loc)
			}
			if len(emptyInstalled) > 0 {
				_, _ = fmt.Fprintf(w, "    installed (0 files): %s\n", strings.Join(emptyInstalled, ", "))
			}
		}
	}

	if len(withoutLogs) > 0 {
		_, _ = fmt.Fprintf(w, "\nHosts with no log files yet (%d):\n", len(withoutLogs))
		for _, n := range withoutLogs {
			osTag := n.OS
			if osTag == "" {
				osTag = "unknown"
			}
			var emptyInstalled []string
			for _, s := range n.Sources {
				if s.Installed {
					emptyInstalled = append(emptyInstalled, s.App)
				}
			}
			if len(emptyInstalled) > 0 {
				_, _ = fmt.Fprintf(w, "  %-16s (%s) installed (0 files): %s\n", n.Node, osTag, strings.Join(emptyInstalled, ", "))
			} else {
				_, _ = fmt.Fprintf(w, "  %-16s (%s) none installed\n", n.Node, osTag)
			}
		}
	}

	if len(unreachable) > 0 {
		_, _ = fmt.Fprintf(w, "\nUnreachable hosts (%d):\n", len(unreachable))
		for _, n := range unreachable {
			_, _ = fmt.Fprintf(w, "  %-16s unreachable (%s)\n", n.Node, n.Error)
		}
	}

	_, _ = fmt.Fprintf(w, "\nsummary: %d/%d nodes reached, %d with logs\n",
		len(withLogs)+len(withoutLogs), len(rep.Nodes), len(withLogs))
}

// runStore pulls the requested redacted log window on demand and explicitly stores it as a Dialtone blob.
func runStore(ctx context.Context, env Env, opts Options, stdout, stderr io.Writer) int {
	since := strings.TrimSpace(opts.Store.Since)
	if since == "" {
		since = "20m"
	}
	apps := append([]string(nil), opts.Store.Apps...)
	if opts.Store.IncludeOS {
		if len(apps) == 0 {
			apps = append(AgentAppNames(), "os")
		} else {
			apps = append(apps, "os")
		}
	}
	lines := opts.Store.Lines
	if lines <= 0 {
		lines = DefaultCaptureLines
	}

	// Normalize --node all into mesh-wide fan-out (nil Nodes).
	var targetNodes []string
	for _, raw := range opts.Store.Nodes {
		for _, part := range strings.Split(raw, ",") {
			n := strings.TrimSpace(part)
			if n == "" || strings.EqualFold(n, "all") {
				continue
			}
			targetNodes = append(targetNodes, n)
		}
	}

	collectAndStore := func(runCtx context.Context, seen map[string]bool, emitLines bool) (StoreReport, int) {
		// Reuse runAgent's read-only mesh/local collector in finite JSON mode to gather the redacted slice.
		agentOpts := opts
		agentOpts.Command = "agent"
		agentOpts.Agent = AgentOptions{
			Since:      since,
			Nodes:      targetNodes,
			Apps:       apps,
			Grep:       opts.Store.Grep,
			IgnoreCase: opts.Store.IgnoreCase,
			Lines:      lines,
			Timeout:    opts.Store.Timeout,
			JSON:       true,
			LocalOnly:  opts.Store.LocalOnly,
			Follow:     false,
			NoFollow:   true,
		}
		var agentBuf, agentErr bytes.Buffer
		if code := runAgent(runCtx, env, agentOpts, &agentBuf, &agentErr); code != 0 {
			if agentErr.Len() > 0 {
				_, _ = io.Copy(stderr, &agentErr)
			}
			return StoreReport{}, code
		}
		var pulled AgentReport
		if err := json.Unmarshal(agentBuf.Bytes(), &pulled); err != nil {
			logfmt.Error(stderr, "dialtone logs store: decode pulled logs: %v", err)
			return StoreReport{}, 1
		}

		var payload bytes.Buffer
		newLines := 0
		for _, m := range pulled.Lines {
			ts := m.Timestamp
			if ts == "" {
				ts = pulled.GeneratedAt
			}
			_, _ = fmt.Fprintf(&payload, "[%s/%s] %s %s\n", m.Node, m.App, ts, m.Text)
			if emitLines {
				k := m.Node + "|" + m.App + "|" + m.File + "|" + ts + "|" + m.Text
				if !seen[k] {
					seen[k] = true
					newLines++
					if opts.Store.JSON {
						if b, err := json.Marshal(m); err == nil {
							_, _ = stdout.Write(append(b, '\n'))
						}
					} else {
						logfmt.Info(stdout, "[%s/%s] %s %s", m.Node, m.App, ts, m.Text)
					}
				}
			}
		}
		rawBytes := payload.Bytes()
		sumArr := sha256.Sum256(rawBytes)
		sumHex := hex.EncodeToString(sumArr[:])

		rep := StoreReport{
			Schema:    "dialtone.logs.store.v1",
			Since:     since,
			DryRun:    opts.Store.DryRun,
			LineCount: len(pulled.Lines),
			ByteSize:  int64(len(rawBytes)),
			SHA256:    sumHex,
			Nodes:     pulled.Nodes,
		}

		if !opts.Store.DryRun && len(pulled.Lines) > 0 && (!emitLines || newLines > 0) {
			store := resolveStore(env, opts)
			if err := os.MkdirAll(store.ChunksDir(), 0o755); err != nil {
				logfmt.Error(stderr, "dialtone logs store: mkdir chunks: %v", err)
				return rep, 1
			}
			chunkPath := filepath.Join(store.ChunksDir(), sumHex+".log")
			if err := atomicWriteFile(chunkPath, rawBytes, 0o600); err != nil {
				logfmt.Error(stderr, "dialtone logs store: write chunk: %v", err)
				return rep, 1
			}
			rep.ChunkPath = chunkPath

			client := resolveBlobClient(env, opts)
			shareRes, err := client.Share(runCtx, chunkPath)
			if err != nil {
				logfmt.Error(stderr, "dialtone logs store: share blob: %v", err)
				return rep, 1
			}
			rep.BlobTicket = shareRes.TicketURI

			now := resolveNow(opts)
			firstTS := now.Format(time.RFC3339)
			lastTS := firstTS
			if pulled.Lines[0].Timestamp != "" {
				firstTS = pulled.Lines[0].Timestamp
			}
			if pulled.Lines[len(pulled.Lines)-1].Timestamp != "" {
				lastTS = pulled.Lines[len(pulled.Lines)-1].Timestamp
			}
			blobHash := shareRes.Blake3Hash
			if blobHash == "" {
				blobHash = shareRes.Digest
			}
			rec := ChunkRecord{
				SHA256:         sumHex,
				BlobTicket:     shareRes.TicketURI,
				BlobHash:       blobHash,
				Host:           resolveHost(env, opts),
				App:            "bundle",
				Provider:       "dialtone",
				Model:          "unknown",
				FirstTimestamp: firstTS,
				LastTimestamp:  lastTS,
				CapturedAt:     now.Format(time.RFC3339),
				LineCount:      len(pulled.Lines),
				ByteSize:       int64(len(rawBytes)),
				ChunkFile:      chunkPath,
			}
			if _, _, _, err := store.Merge(rec); err != nil {
				logfmt.Error(stderr, "dialtone logs store: index merge: %v", err)
				return rep, 1
			}
		}
		return rep, 0
	}

	if opts.Store.JSON && !opts.Store.Follow {
		rep, code := collectAndStore(ctx, map[string]bool{}, false)
		if code != 0 {
			return code
		}
		enc := json.NewEncoder(stdout)
		enc.SetIndent("", "  ")
		_ = enc.Encode(rep)
		return 0
	}

	seen := map[string]bool{}
	rep, code := collectAndStore(ctx, seen, true)
	if code != 0 {
		return code
	}

	if !opts.Store.JSON {
		if opts.Store.DryRun {
			logfmt.Info(stdout, "dry-run store: %d lines (%d bytes) sha256=%s (not written to blob store)",
				rep.LineCount, rep.ByteSize, rep.SHA256)
		} else if rep.LineCount == 0 {
			logfmt.Info(stdout, "no matching log lines found for --since %s (nothing stored)", rep.Since)
		} else {
			logfmt.Info(stdout, "stored log blob: lines=%d bytes=%d sha256=%s",
				rep.LineCount, rep.ByteSize, rep.SHA256)
		}
	}

	if !opts.Store.Follow {
		return 0
	}

	followCtx := ctx
	var cancel context.CancelFunc
	if opts.Store.FollowTimeout > 0 {
		followCtx, cancel = context.WithTimeout(ctx, opts.Store.FollowTimeout)
		defer cancel()
	}
	ticker := time.NewTicker(25 * time.Millisecond)
	defer ticker.Stop()
	for {
		select {
		case <-followCtx.Done():
			return 0
		case <-ticker.C:
			_, _ = collectAndStore(followCtx, seen, true)
		}
	}
}
