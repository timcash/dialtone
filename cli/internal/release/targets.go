package release

import (
	"fmt"
	"regexp"
	"runtime"
	"strings"
)

const (
	// DefaultAgentRepo is the canonical upstream repository for the standalone dialtone-agent plugin.
	DefaultAgentRepo = "https://github.com/timcash/dialtone-agent.git"

	// DefaultAgentRef is the pinned commit SHA on timcash/dialtone-agent main used when
	// building dialtone-agent from git without an explicit --agent-ref or --agent-dir override.
	// This is the merged logging work, not release/v0.3.1 (18905b5).
	DefaultAgentRef = "64b6c5ee7be2ee9ed951dbcaf93b6ba7d98298a9"

	// ChecksumsFileName is the combined SHA-256 checksum manifest written for release builds.
	ChecksumsFileName = "checksums.txt"
)

// Target describes a Go binary build target managed by the dialtone CLI.
type Target struct {
	Name        string `json:"name"`
	Binary      string `json:"binary"`
	Package     string `json:"package"`
	External    bool   `json:"external"`
	Description string `json:"description"`
}

// Platform identifies a Go compilation target (GOOS/GOARCH).
type Platform struct {
	GOOS   string `json:"goos"`
	GOARCH string `json:"goarch"`
}

// String returns the canonical "goos/goarch" form.
func (p Platform) String() string {
	return p.GOOS + "/" + p.GOARCH
}

// ExeSuffix returns ".exe" for Windows targets and "" elsewhere.
func (p Platform) ExeSuffix() string {
	if p.GOOS == "windows" {
		return ".exe"
	}
	return ""
}

// PlannedAsset describes a binary asset and its companion checksum file in a build matrix.
type PlannedAsset struct {
	Target       Target   `json:"target"`
	Platform     Platform `json:"platform"`
	AssetName    string   `json:"asset_name"`
	ChecksumName string   `json:"checksum_name"`
}

// DefaultReleasePlatforms is the cross-build platform matrix used by `dialtone tag`.
var DefaultReleasePlatforms = []Platform{
	{GOOS: "linux", GOARCH: "amd64"},
	{GOOS: "linux", GOARCH: "arm64"},
	{GOOS: "darwin", GOARCH: "arm64"},
	{GOOS: "darwin", GOARCH: "amd64"},
}

var allTargets = []Target{
	{
		Name:        "dialtone",
		Binary:      "dialtone-cli",
		Package:     "./cmd/dialtone",
		External:    false,
		Description: "Dialtone Go CLI (dev, build, logs, repair, and release workflow)",
	},
	{
		Name:        "logs",
		Binary:      "dialtone-logs",
		Package:     "./cmd/dialtone-logs",
		External:    false,
		Description: "Standalone Dialtone logs plugin for desktop apps and CLI agents",
	},
	{
		Name:        "dialtone-agent",
		Binary:      "dialtone-agent",
		Package:     ".",
		External:    true,
		Description: "Standalone Dialtone agent plugin from timcash/dialtone-agent",
	},
}

// AllTargets returns a copy of all supported Go build targets in deterministic order.
func AllTargets() []Target {
	out := make([]Target, len(allTargets))
	copy(out, allTargets)
	return out
}

// HostPlatform returns the GOOS/GOARCH of the current machine.
func HostPlatform() Platform {
	return Platform{
		GOOS:   runtime.GOOS,
		GOARCH: runtime.GOARCH,
	}
}

// ResolveTargets resolves one or more target names (or comma-separated lists) into canonical Targets.
// Passing no names or "all" returns AllTargets().
func ResolveTargets(names []string) ([]Target, error) {
	var tokens []string
	for _, raw := range names {
		for _, part := range strings.Split(raw, ",") {
			tok := strings.ToLower(strings.TrimSpace(part))
			if tok != "" {
				tokens = append(tokens, tok)
			}
		}
	}
	if len(tokens) == 0 {
		return AllTargets(), nil
	}

	seen := make(map[string]bool, len(allTargets))
	var resolved []Target
	addTarget := func(t Target) {
		if !seen[t.Name] {
			seen[t.Name] = true
			resolved = append(resolved, t)
		}
	}

	for _, tok := range tokens {
		switch tok {
		case "all":
			for _, t := range allTargets {
				addTarget(t)
			}
		case "dialtone", "dialtone-cli", "cli":
			addTarget(allTargets[0])
		case "logs", "dialtone-logs":
			addTarget(allTargets[1])
		case "dialtone-agent", "agent":
			addTarget(allTargets[2])
		default:
			return nil, fmt.Errorf("unknown build target %q (valid targets: dialtone, logs, dialtone-agent, all)", tok)
		}
	}
	return resolved, nil
}

// ParsePlatforms parses a comma-separated list of "goos/goarch" specs.
// An empty spec returns a copy of DefaultReleasePlatforms.
func ParsePlatforms(spec string) ([]Platform, error) {
	if strings.TrimSpace(spec) == "" {
		out := make([]Platform, len(DefaultReleasePlatforms))
		copy(out, DefaultReleasePlatforms)
		return out, nil
	}
	seen := make(map[string]bool)
	var out []Platform
	for _, raw := range strings.Split(spec, ",") {
		part := strings.ToLower(strings.TrimSpace(raw))
		if part == "" {
			continue
		}
		pieces := strings.Split(part, "/")
		if len(pieces) != 2 || strings.TrimSpace(pieces[0]) == "" || strings.TrimSpace(pieces[1]) == "" {
			return nil, fmt.Errorf("invalid platform %q (expected goos/goarch, e.g. linux/amd64)", raw)
		}
		p := Platform{GOOS: strings.TrimSpace(pieces[0]), GOARCH: strings.TrimSpace(pieces[1])}
		if !isSafeIdent(p.GOOS) || !isSafeIdent(p.GOARCH) {
			return nil, fmt.Errorf("invalid platform %q (must use lowercase letters, digits, or underscore)", raw)
		}
		key := p.String()
		if !seen[key] {
			seen[key] = true
			out = append(out, p)
		}
	}
	if len(out) == 0 {
		return nil, fmt.Errorf("no valid platforms specified")
	}
	return out, nil
}

// AssetName returns the predictable binary filename for a target and platform.
// Example: dialtone-cli-linux-amd64, dialtone-logs-darwin-arm64, dialtone-agent-linux-arm64.
func AssetName(target Target, p Platform) string {
	return fmt.Sprintf("%s-%s-%s%s", target.Binary, p.GOOS, p.GOARCH, p.ExeSuffix())
}

// ChecksumAssetName returns the per-binary SHA-256 filename ("<asset>.sha256").
func ChecksumAssetName(assetName string) string {
	return assetName + ".sha256"
}

// PlanAssets computes the deterministic target x platform asset list.
func PlanAssets(targets []Target, platforms []Platform) []PlannedAsset {
	planned := make([]PlannedAsset, 0, len(targets)*len(platforms))
	for _, t := range targets {
		for _, p := range platforms {
			name := AssetName(t, p)
			planned = append(planned, PlannedAsset{
				Target:       t,
				Platform:     p,
				AssetName:    name,
				ChecksumName: ChecksumAssetName(name),
			})
		}
	}
	return planned
}

var semverTagRE = regexp.MustCompile(`^v[0-9]+\.[0-9]+\.[0-9]+(-[A-Za-z0-9][A-Za-z0-9.-]*)?$`)

// ValidateVersionTag validates and normalizes a release version tag (e.g. "v0.7.0" or "0.7.0" -> "v0.7.0").
func ValidateVersionTag(raw string) (string, error) {
	v := strings.TrimSpace(raw)
	if v == "" {
		return "", fmt.Errorf("version tag is required (expected format vX.Y.Z)")
	}
	if !strings.HasPrefix(v, "v") && len(v) > 0 && v[0] >= '0' && v[0] <= '9' {
		v = "v" + v
	}
	if !semverTagRE.MatchString(v) {
		return "", fmt.Errorf("invalid version %q (expected semver tag like vX.Y.Z or vX.Y.Z-rc.1)", raw)
	}
	return v, nil
}

// IsPrereleaseVersion reports whether a normalized semver tag includes a prerelease suffix.
func IsPrereleaseVersion(tag string) bool {
	return strings.Contains(tag, "-")
}

func isSafeIdent(s string) bool {
	for i := 0; i < len(s); i++ {
		c := s[i]
		if !((c >= 'a' && c <= 'z') || (c >= '0' && c <= '9') || c == '_') {
			return false
		}
	}
	return len(s) > 0
}
