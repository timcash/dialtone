package applogs

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"strings"
	"time"
)

// MeshNode describes a discovered node on the active Dialtone channel.
type MeshNode struct {
	Name    string `json:"node"`
	OS      string `json:"os,omitempty"`
	Arch    string `json:"arch,omitempty"`
	Version string `json:"version,omitempty"`
	Local   bool   `json:"local"`
}

// BuildRemoteDialtoneCommand builds a remote shell command for `dialtone exec`
// that invokes the installed full-path dialtone binary when present, falling back
// to `dialtone` on PATH.
//
// On Windows peers (PowerShell): tries `$env:USERPROFILE\.dialtone\bin\dialtone.exe`,
// falling back to `dialtone`.
// On Unix peers (macOS/Linux Bash): tries `"$HOME/.dialtone/bin/dialtone"`,
// falling back to `dialtone`.
func BuildRemoteDialtoneCommand(targetOS string, subArgs []string) string {
	if isWindowsOS(targetOS) {
		quoted := make([]string, len(subArgs))
		for i, a := range subArgs {
			quoted[i] = quotePowerShellArg(a)
		}
		argStr := strings.Join(quoted, " ")
		if argStr != "" {
			argStr = " " + argStr
		}
		return fmt.Sprintf(
			`if (Test-Path "$env:USERPROFILE\.dialtone\bin\dialtone.exe") { & "$env:USERPROFILE\.dialtone\bin\dialtone.exe"%s } else { dialtone%s }`,
			argStr,
			argStr,
		)
	}

	quoted := make([]string, len(subArgs))
	for i, a := range subArgs {
		quoted[i] = quoteBashArg(a)
	}
	argStr := strings.Join(quoted, " ")
	if argStr != "" {
		argStr = " " + argStr
	}
	return fmt.Sprintf(
		`if [ -x "$HOME/.dialtone/bin/dialtone" ]; then "$HOME/.dialtone/bin/dialtone"%s; else dialtone%s; fi`,
		argStr,
		argStr,
	)
}

func isWindowsOS(osName string) bool {
	return strings.Contains(strings.ToLower(strings.TrimSpace(osName)), "win")
}

func isSafeUnquotedToken(s string) bool {
	if s == "" {
		return false
	}
	for _, r := range s {
		switch {
		case r >= 'a' && r <= 'z':
		case r >= 'A' && r <= 'Z':
		case r >= '0' && r <= '9':
		case r == '-', r == '_', r == '.', r == ':', r == '/', r == '=', r == ',', r == '@', r == '+':
		default:
			return false
		}
	}
	return true
}

func quoteBashArg(s string) string {
	if isSafeUnquotedToken(s) {
		return s
	}
	return "'" + strings.ReplaceAll(s, "'", `'\''`) + "'"
}

func quotePowerShellArg(s string) string {
	if isSafeUnquotedToken(s) {
		return s
	}
	return "'" + strings.ReplaceAll(s, "'", "''") + "'"
}

type daemonMeshResponse struct {
	SelfNode string `json:"self_node"`
	Nodes    []struct {
		Node    string `json:"node"`
		OS      string `json:"os"`
		Arch    string `json:"arch"`
		Version string `json:"version"`
	} `json:"nodes"`
}

type probeCLIResponse struct {
	Node  string `json:"node"`
	Probe struct {
		Beats []struct {
			Peer string `json:"peer"`
			OK   bool   `json:"ok"`
		} `json:"beats"`
	} `json:"probe"`
}

// DiscoverMeshNodes discovers the local node and all mesh peers using existing
// Dialtone interfaces:
//  1. Local loopback daemon `GET /api/mesh` (same endpoint used by `dialtone repair`)
//  2. Fallback: `dialtone probe --json`
//  3. Fallback: local node only
func DiscoverMeshNodes(ctx context.Context, env Env, opts Options) ([]MeshNode, string, error) {
	if opts.DiscoverNodes != nil {
		return opts.DiscoverNodes(ctx, env, opts)
	}

	localName := resolveHost(env, opts)

	// 1. Try local loopback daemon /api/mesh
	if nodes, selfName, err := fetchMeshNodesHTTP(ctx, env, opts); err == nil && len(nodes) > 0 {
		if selfName != "" {
			localName = selfName
		}
		return ensureLocalMeshNode(nodes, localName, env.GOOS), localName, nil
	}

	// 2. Fallback: `dialtone probe --json`
	if nodes, selfName, err := fetchMeshNodesProbeCLI(ctx, opts); err == nil && len(nodes) > 0 {
		if selfName != "" {
			localName = selfName
		}
		return ensureLocalMeshNode(nodes, localName, env.GOOS), localName, nil
	}

	// 3. Fallback: local node only
	return []MeshNode{
		{
			Name:  localName,
			OS:    env.GOOS,
			Local: true,
		},
	}, localName, nil
}

func fetchMeshNodesHTTP(ctx context.Context, env Env, opts Options) ([]MeshNode, string, error) {
	listenAddr := strings.TrimSpace(opts.APIBaseURL)
	if listenAddr == "" {
		listenAddr = ResolveListenAddr(env)
	}
	baseURL, err := loopbackBaseURL(listenAddr)
	if err != nil {
		return nil, "", err
	}
	reqCtx, cancel := context.WithTimeout(ctx, 2*time.Second)
	defer cancel()

	req, err := http.NewRequestWithContext(reqCtx, http.MethodGet, baseURL+"/api/mesh", nil)
	if err != nil {
		return nil, "", err
	}
	client := &http.Client{Timeout: 2 * time.Second}
	resp, err := client.Do(req)
	if err != nil {
		return nil, "", err
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return nil, "", fmt.Errorf("GET %s/api/mesh returned HTTP %d", baseURL, resp.StatusCode)
	}
	var payload daemonMeshResponse
	if err := json.NewDecoder(io.LimitReader(resp.Body, 4<<20)).Decode(&payload); err != nil {
		return nil, "", err
	}

	selfName := strings.TrimSpace(payload.SelfNode)
	seen := map[string]bool{}
	var out []MeshNode
	for _, n := range payload.Nodes {
		name := strings.TrimSpace(n.Node)
		if name == "" {
			continue
		}
		key := strings.ToLower(name)
		if seen[key] {
			continue
		}
		seen[key] = true
		out = append(out, MeshNode{
			Name:    name,
			OS:      strings.ToLower(strings.TrimSpace(n.OS)),
			Arch:    strings.TrimSpace(n.Arch),
			Version: strings.TrimSpace(n.Version),
			Local:   selfName != "" && strings.EqualFold(name, selfName),
		})
	}
	return out, selfName, nil
}

func fetchMeshNodesProbeCLI(ctx context.Context, opts Options) ([]MeshNode, string, error) {
	dialtoneBin := opts.DialtoneBin
	if dialtoneBin == "" {
		dialtoneBin = resolveDialtoneBinary()
	}
	runner := opts.ExecRunner
	if runner == nil {
		runner = defaultExecRunner
	}
	probeCtx, cancel := context.WithTimeout(ctx, 4*time.Second)
	defer cancel()

	var stdout, stderr bytes.Buffer
	if err := runner(probeCtx, dialtoneBin, []string{"probe", "--json"}, &stdout, &stderr); err != nil {
		return nil, "", err
	}
	raw := extractJSONObject(stdout.String())
	if raw == "" {
		return nil, "", fmt.Errorf("probe --json returned no JSON object")
	}
	var payload probeCLIResponse
	if err := json.Unmarshal([]byte(raw), &payload); err != nil {
		return nil, "", err
	}
	selfName := strings.TrimSpace(payload.Node)
	seen := map[string]bool{}
	var out []MeshNode
	if selfName != "" {
		seen[strings.ToLower(selfName)] = true
		out = append(out, MeshNode{Name: selfName, Local: true})
	}
	for _, b := range payload.Probe.Beats {
		name := strings.TrimSpace(b.Peer)
		if name == "" {
			continue
		}
		key := strings.ToLower(name)
		if seen[key] {
			continue
		}
		seen[key] = true
		out = append(out, MeshNode{
			Name:  name,
			Local: selfName != "" && strings.EqualFold(name, selfName),
		})
	}
	return out, selfName, nil
}

func ensureLocalMeshNode(nodes []MeshNode, localName, localOS string) []MeshNode {
	if localName == "" {
		return nodes
	}
	for i := range nodes {
		if strings.EqualFold(nodes[i].Name, localName) {
			nodes[i].Local = true
			if nodes[i].OS == "" {
				nodes[i].OS = localOS
			}
			return nodes
		}
	}
	return append([]MeshNode{{Name: localName, OS: localOS, Local: true}}, nodes...)
}

// lookupPeerOS determines a remote peer's OS if known from opts.PeerOS, opts.DiscoverNodes,
// or the local loopback daemon /api/mesh (only queried when opts.ExecRunner is nil so unit
// tests with fake runners stay hermetic).
func lookupPeerOS(ctx context.Context, env Env, opts Options, node string) string {
	target := strings.TrimSpace(node)
	if target == "" {
		return ""
	}
	if opts.PeerOS != nil {
		for k, v := range opts.PeerOS {
			if strings.EqualFold(strings.TrimSpace(k), target) {
				return strings.ToLower(strings.TrimSpace(v))
			}
		}
	}
	if opts.DiscoverNodes != nil {
		if nodes, _, err := opts.DiscoverNodes(ctx, env, opts); err == nil {
			for _, n := range nodes {
				if strings.EqualFold(n.Name, target) {
					return strings.ToLower(strings.TrimSpace(n.OS))
				}
			}
		}
		return ""
	}
	if opts.ExecRunner != nil {
		// Hermetic test runner without explicit PeerOS / DiscoverNodes: do not probe live daemon.
		return ""
	}
	if nodes, _, err := fetchMeshNodesHTTP(ctx, env, opts); err == nil {
		for _, n := range nodes {
			if strings.EqualFold(n.Name, target) {
				return strings.ToLower(strings.TrimSpace(n.OS))
			}
		}
	}
	return ""
}

func extractJSONObject(raw string) string {
	start := strings.IndexByte(raw, '{')
	end := strings.LastIndexByte(raw, '}')
	if start < 0 || end < start {
		return ""
	}
	return strings.TrimSpace(raw[start : end+1])
}
