package release

import (
	"context"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strconv"
	"strings"

	rt "github.com/timcash/dialtone/cli/internal/runtime"
)

// Artifact describes one built binary staged in the output directory along with its SHA-256 digest.
type Artifact struct {
	Target     string `json:"target"`
	Binary     string `json:"binary"`
	GOOS       string `json:"goos"`
	GOARCH     string `json:"goarch"`
	Name       string `json:"name"`
	Path       string `json:"path"`
	SHA256     string `json:"sha256"`
	SHA256Path string `json:"sha256_path"`
	Bytes      int64  `json:"bytes"`
	Source     string `json:"source"`
}

// BuildOptions configures a single-platform or cross-platform Go build matrix.
type BuildOptions struct {
	RepoRoot           string
	CLIDir             string
	OutDir             string
	Targets            []Target
	Platforms          []Platform
	AgentSource        AgentSourceOptions
	WriteChecksumsFile bool
	LogOut             io.Writer
}

// BuildResult summarizes the binaries and checksum files produced by BuildMatrix.
type BuildResult struct {
	OutDir        string           `json:"out_dir"`
	Artifacts     []Artifact       `json:"artifacts"`
	ChecksumsFile string           `json:"checksums_file,omitempty"`
	AgentSource   *AgentSourceInfo `json:"agent_source,omitempty"`
}

// BuildMatrix compiles every target x platform pair with CGO_ENABLED=0 and writes each binary
// atomically into opts.OutDir along with a companion .sha256 file (and optional checksums.txt).
func BuildMatrix(ctx context.Context, opts BuildOptions) (*BuildResult, error) {
	if len(opts.Targets) == 0 {
		return nil, fmt.Errorf("at least one build target is required")
	}
	if len(opts.Platforms) == 0 {
		return nil, fmt.Errorf("at least one build platform is required")
	}
	if strings.TrimSpace(opts.OutDir) == "" {
		return nil, fmt.Errorf("output directory is required")
	}

	outDir, err := filepath.Abs(opts.OutDir)
	if err != nil {
		return nil, fmt.Errorf("resolve output directory: %w", err)
	}
	if err := os.MkdirAll(outDir, 0o755); err != nil {
		return nil, fmt.Errorf("create output directory %s: %w", outDir, err)
	}

	goBin, err := rt.LookupTool("go")
	if err != nil {
		return nil, err
	}

	var agentInfo *AgentSourceInfo
	for _, t := range opts.Targets {
		if t.External {
			agentOpts := opts.AgentSource
			if strings.TrimSpace(agentOpts.CacheDir) == "" {
				agentOpts.CacheDir = filepath.Join(outDir, ".cache", "dialtone-agent")
			}
			resolved, err := ResolveAgentSource(ctx, agentOpts, opts.LogOut)
			if err != nil {
				return nil, err
			}
			agentInfo = &resolved
			break
		}
	}

	planned := PlanAssets(opts.Targets, opts.Platforms)
	artifacts := make([]Artifact, 0, len(planned))

	// Cache per-module GOTOOLCHAIN adjustment so we only inspect go.mod once per module.
	toolchainEnvByDir := map[string][]string{}

	for _, item := range planned {
		moduleDir := opts.CLIDir
		sourceLabel := "cli/" + strings.TrimPrefix(item.Target.Package, "./")
		if item.Target.External {
			moduleDir = agentInfo.Dir
			sourceLabel = agentInfo.DisplayLabel()
		}

		tcEnv, ok := toolchainEnvByDir[moduleDir]
		if !ok {
			tcEnv = resolveModuleToolchainEnv(ctx, goBin, moduleDir)
			toolchainEnvByDir[moduleDir] = tcEnv
		}

		if opts.LogOut != nil {
			_, _ = fmt.Fprintf(opts.LogOut, "==> Building %s (%s) -> %s\n", item.Target.Name, item.Platform.String(), item.AssetName)
		}

		dst := filepath.Join(outDir, item.AssetName)
		tmpFile, err := os.CreateTemp(outDir, ".build-*.tmp")
		if err != nil {
			return nil, fmt.Errorf("create temp output for %s: %w", item.AssetName, err)
		}
		tmpPath := tmpFile.Name()
		_ = tmpFile.Close()

		extraEnv := make([]string, 0, 3+len(tcEnv))
		extraEnv = append(extraEnv,
			"CGO_ENABLED=0",
			"GOOS="+item.Platform.GOOS,
			"GOARCH="+item.Platform.GOARCH,
		)
		extraEnv = append(extraEnv, tcEnv...)

		res, buildErr := rt.RunCommand(
			ctx,
			moduleDir,
			extraEnv,
			nil,
			goBin,
			"build",
			"-trimpath",
			"-ldflags", "-s -w",
			"-o", tmpPath,
			item.Target.Package,
		)
		if buildErr != nil {
			_ = os.Remove(tmpPath)
			return nil, fmt.Errorf("go build %s (%s) failed (exit %d): %w\n%s", item.Target.Name, item.Platform.String(), res.ExitCode, buildErr, res.Output)
		}

		if err := os.Chmod(tmpPath, 0o755); err != nil {
			_ = os.Remove(tmpPath)
			return nil, fmt.Errorf("chmod %s: %w", dst, err)
		}
		if err := os.Rename(tmpPath, dst); err != nil {
			_ = os.Remove(tmpPath)
			return nil, fmt.Errorf("stage %s: %w", dst, err)
		}

		digest, size, err := rt.HashFile(dst)
		if err != nil {
			return nil, fmt.Errorf("hash %s: %w", dst, err)
		}
		if err := rt.WriteSHA256File(dst, digest); err != nil {
			return nil, fmt.Errorf("write sha256 for %s: %w", dst, err)
		}

		artifacts = append(artifacts, Artifact{
			Target:     item.Target.Name,
			Binary:     item.Target.Binary,
			GOOS:       item.Platform.GOOS,
			GOARCH:     item.Platform.GOARCH,
			Name:       item.AssetName,
			Path:       dst,
			SHA256:     digest,
			SHA256Path: dst + ".sha256",
			Bytes:      size,
			Source:     sourceLabel,
		})
	}

	result := &BuildResult{
		OutDir:      outDir,
		Artifacts:   artifacts,
		AgentSource: agentInfo,
	}

	if opts.WriteChecksumsFile {
		sumsPath := filepath.Join(outDir, ChecksumsFileName)
		if _, _, err := WriteChecksumsFile(sumsPath, artifacts); err != nil {
			return nil, err
		}
		result.ChecksumsFile = sumsPath
	}

	return result, nil
}

// WriteChecksumsFile writes a sorted sha256sum-compatible checksums file for all built binaries.
func WriteChecksumsFile(path string, artifacts []Artifact) (string, int64, error) {
	sorted := make([]Artifact, len(artifacts))
	copy(sorted, artifacts)
	sort.Slice(sorted, func(i, j int) bool {
		return sorted[i].Name < sorted[j].Name
	})

	var b strings.Builder
	for _, a := range sorted {
		_, _ = fmt.Fprintf(&b, "%s  %s\n", a.SHA256, a.Name)
	}
	if err := os.WriteFile(path, []byte(b.String()), 0o644); err != nil {
		return "", 0, fmt.Errorf("write checksums file %s: %w", path, err)
	}
	return rt.HashFile(path)
}

var (
	goModDirectiveRE = regexp.MustCompile(`(?m)^go\s+([0-9]+)\.([0-9]+)(?:\.([0-9]+))?\s*$`)
	goVersionRE      = regexp.MustCompile(`go([0-9]+)\.([0-9]+)(?:\.([0-9]+))?`)
)

// resolveModuleToolchainEnv works around a Go 1.22 GOTOOLCHAIN bug where a module's two-part
// directive (such as "go 1.24" in timcash/dialtone-agent/go.mod) causes Go 1.22 to request
// "go1.24" instead of "go1.24.0". If the host Go is already >= the module version, or the user
// explicitly set GOTOOLCHAIN (other than "auto"), nothing is overridden.
func resolveModuleToolchainEnv(ctx context.Context, goBin, moduleDir string) []string {
	existing := strings.TrimSpace(os.Getenv("GOTOOLCHAIN"))
	if existing != "" && existing != "auto" {
		return nil
	}

	modBytes, err := os.ReadFile(filepath.Join(moduleDir, "go.mod"))
	if err != nil {
		return nil
	}
	modMatch := goModDirectiveRE.FindSubmatch(modBytes)
	if len(modMatch) < 3 {
		return nil
	}
	reqMajor, _ := strconv.Atoi(string(modMatch[1]))
	reqMinor, _ := strconv.Atoi(string(modMatch[2]))
	hasPatch := len(modMatch) >= 4 && len(modMatch[3]) > 0
	if hasPatch {
		return nil
	}

	res, err := rt.RunCommand(ctx, moduleDir, []string{"GOTOOLCHAIN=local"}, nil, goBin, "version")
	if err != nil {
		return nil
	}
	curMatch := goVersionRE.FindStringSubmatch(res.Output)
	if len(curMatch) < 3 {
		return nil
	}
	curMajor, _ := strconv.Atoi(curMatch[1])
	curMinor, _ := strconv.Atoi(curMatch[2])

	if curMajor > reqMajor || (curMajor == reqMajor && curMinor >= reqMinor) {
		return nil
	}
	return []string{fmt.Sprintf("GOTOOLCHAIN=go%d.%d.0", reqMajor, reqMinor)}
}
