package runtime

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"time"
)

// ToolInfo describes a discovered toolchain binary.
type ToolInfo struct {
	Name    string `json:"name"`
	Path    string `json:"path,omitempty"`
	Version string `json:"version,omitempty"`
	Found   bool   `json:"found"`
	Error   string `json:"error,omitempty"`
}

// CommandResult captures combined stdout/stderr, exit code, and elapsed time.
type CommandResult struct {
	Command  string
	Output   string
	ExitCode int
	Duration time.Duration
}

// ExtraSearchDirs returns standard fallback toolchain directories in priority order.
func ExtraSearchDirs() []string {
	var dirs []string
	if cargoHome := strings.TrimSpace(os.Getenv("CARGO_HOME")); cargoHome != "" {
		dirs = append(dirs, filepath.Join(cargoHome, "bin"))
	}
	if home, err := os.UserHomeDir(); err == nil && home != "" {
		dirs = append(dirs, filepath.Join(home, ".cargo", "bin"))
	}
	if userProfile := strings.TrimSpace(os.Getenv("USERPROFILE")); userProfile != "" {
		dirs = append(dirs, filepath.Join(userProfile, ".cargo", "bin"))
	}
	if runtime.GOOS != "windows" {
		dirs = append(dirs, "/usr/local/go/bin")
	} else {
		dirs = append(dirs, `C:\Program Files\Go\bin`)
	}
	return dedupeStrings(dirs)
}

// LookupTool locates a binary on PATH or in standard cargo/go fallback locations.
func LookupTool(names ...string) (string, error) {
	for _, name := range names {
		if p, err := exec.LookPath(name); err == nil {
			return p, nil
		}
		for _, dir := range ExtraSearchDirs() {
			for _, candidate := range toolCandidates(dir, name) {
				if info, err := os.Stat(candidate); err == nil && !info.IsDir() {
					return candidate, nil
				}
			}
		}
	}
	return "", fmt.Errorf("tool not found (%s); checked PATH and %s", strings.Join(names, ", "), strings.Join(ExtraSearchDirs(), ", "))
}

// LookupPython finds a working Python 3 interpreter, skipping broken Windows Store aliases.
func LookupPython() (string, []string, error) {
	type candidate struct {
		bin  string
		args []string
	}
	candidates := []candidate{
		{bin: "python3"},
		{bin: "python"},
	}
	if runtime.GOOS == "windows" {
		candidates = []candidate{
			{bin: "python"},
			{bin: "py", args: []string{"-3"}},
			{bin: "python3"},
		}
	}
	var lastErr error
	for _, c := range candidates {
		path, err := LookupTool(c.bin)
		if err != nil {
			lastErr = err
			continue
		}
		args := append(append([]string{}, c.args...), "--version")
		out, err := exec.Command(path, args...).CombinedOutput()
		text := strings.TrimSpace(string(out))
		if err == nil && strings.HasPrefix(text, "Python 3.") {
			return path, c.args, nil
		}
		lastErr = fmt.Errorf("%s --version failed: %s", path, text)
	}
	if lastErr != nil {
		return "", nil, fmt.Errorf("python 3 not available: %w", lastErr)
	}
	return "", nil, errors.New("python 3 not available")
}

// ProbeTool locates a tool and reads its first version line.
func ProbeTool(displayName string, names []string, versionArgs []string) ToolInfo {
	info := ToolInfo{Name: displayName}
	path, err := LookupTool(names...)
	if err != nil {
		info.Error = err.Error()
		return info
	}
	info.Path = path
	cmd := exec.Command(path, versionArgs...)
	cmd.Env = AugmentedEnv(nil)
	out, err := cmd.CombinedOutput()
	firstLine := firstNonEmptyLine(string(out))
	if err != nil {
		info.Error = fmt.Sprintf("%v (%s)", err, firstLine)
		return info
	}
	info.Found = true
	info.Version = firstLine
	return info
}

// ProbePython probes a working Python 3 runtime.
func ProbePython() ToolInfo {
	info := ToolInfo{Name: "python3"}
	path, prefixArgs, err := LookupPython()
	if err != nil {
		info.Error = err.Error()
		return info
	}
	args := append(append([]string{}, prefixArgs...), "--version")
	out, err := exec.Command(path, args...).CombinedOutput()
	if err != nil {
		info.Path = path
		info.Error = err.Error()
		return info
	}
	info.Path = path
	info.Found = true
	info.Version = firstNonEmptyLine(string(out))
	return info
}

// AugmentedEnv returns os.Environ() with fallback toolchain directories prepended to PATH
// and optional key=value overrides appended.
func AugmentedEnv(extra []string) []string {
	env := os.Environ()
	extras := ExtraSearchDirs()
	pathKey := "PATH"
	pathIdx := -1
	curPath := ""
	for i, kv := range env {
		if idx := strings.IndexByte(kv, '='); idx > 0 {
			k := kv[:idx]
			if strings.EqualFold(k, "PATH") {
				pathKey = k
				pathIdx = i
				curPath = kv[idx+1:]
				break
			}
		}
	}
	var parts []string
	for _, d := range extras {
		if info, err := os.Stat(d); err == nil && info.IsDir() {
			parts = append(parts, d)
		}
	}
	if curPath != "" {
		parts = append(parts, curPath)
	}
	newPath := strings.Join(dedupeStrings(parts), string(os.PathListSeparator))
	if pathIdx >= 0 {
		env[pathIdx] = pathKey + "=" + newPath
	} else {
		env = append(env, pathKey+"="+newPath)
	}
	env = append(env, extra...)
	return env
}

// RunCommand executes a command in dir, streaming to outW if non-nil while capturing combined output.
func RunCommand(ctx context.Context, dir string, extraEnv []string, outW io.Writer, bin string, args ...string) (CommandResult, error) {
	started := time.Now()
	cmd := exec.CommandContext(ctx, bin, args...)
	cmd.Dir = dir
	cmd.Env = AugmentedEnv(extraEnv)

	var buf bytes.Buffer
	var mu sync.Mutex
	writer := &syncWriter{buf: &buf, stream: outW, mu: &mu}
	cmd.Stdout = writer
	cmd.Stderr = writer

	err := cmd.Run()
	elapsed := time.Since(started)
	exitCode := 0
	if err != nil {
		var exitErr *exec.ExitError
		if errors.As(err, &exitErr) {
			exitCode = exitErr.ExitCode()
		} else {
			exitCode = 1
		}
	}
	res := CommandResult{
		Command:  strings.TrimSpace(bin + " " + strings.Join(args, " ")),
		Output:   buf.String(),
		ExitCode: exitCode,
		Duration: elapsed,
	}
	return res, err
}

type syncWriter struct {
	buf    *bytes.Buffer
	stream io.Writer
	mu     *sync.Mutex
}

func (w *syncWriter) Write(p []byte) (int, error) {
	w.mu.Lock()
	defer w.mu.Unlock()
	_, _ = w.buf.Write(p)
	if w.stream != nil {
		_, _ = w.stream.Write(p)
	}
	return len(p), nil
}

// ExeSuffix returns ".exe" on Windows and "" elsewhere.
func ExeSuffix() string {
	if runtime.GOOS == "windows" {
		return ".exe"
	}
	return ""
}

// PlatformAssetName returns the canonical platform asset filename for dialtone.
func PlatformAssetName(binaryName string) string {
	osName := runtime.GOOS
	if osName == "darwin" {
		osName = "macos"
	}
	archName := runtime.GOARCH
	if archName == "amd64" {
		archName = "x86_64"
	}
	return fmt.Sprintf("%s-%s-%s%s", binaryName, osName, archName, ExeSuffix())
}

// CopyFileWithSHA256 copies src to dst, writes dst+".sha256" in sha256sum format, and returns the hex digest and size.
func CopyFileWithSHA256(src, dst string) (string, int64, error) {
	if err := os.MkdirAll(filepath.Dir(dst), 0o755); err != nil {
		return "", 0, fmt.Errorf("create output dir: %w", err)
	}
	in, err := os.Open(src)
	if err != nil {
		return "", 0, fmt.Errorf("open %s: %w", src, err)
	}
	defer in.Close()

	mode := os.FileMode(0o755)
	if info, err := in.Stat(); err == nil {
		mode = info.Mode()
	}
	tmp, err := os.CreateTemp(filepath.Dir(dst), ".copy-*.tmp")
	if err != nil {
		return "", 0, fmt.Errorf("create temp for %s: %w", dst, err)
	}
	tmpPath := tmp.Name()
	h := sha256.New()
	n, copyErr := io.Copy(io.MultiWriter(tmp, h), in)
	closeErr := tmp.Close()
	if copyErr != nil {
		_ = os.Remove(tmpPath)
		return "", 0, fmt.Errorf("copy %s -> %s: %w", src, dst, copyErr)
	}
	if closeErr != nil {
		_ = os.Remove(tmpPath)
		return "", 0, fmt.Errorf("close %s: %w", tmpPath, closeErr)
	}
	if err := os.Chmod(tmpPath, mode); err != nil {
		_ = os.Remove(tmpPath)
		return "", 0, fmt.Errorf("chmod %s: %w", tmpPath, err)
	}
	if err := os.Rename(tmpPath, dst); err != nil {
		_ = os.Remove(tmpPath)
		return "", 0, fmt.Errorf("rename %s -> %s: %w", tmpPath, dst, err)
	}
	digest := hex.EncodeToString(h.Sum(nil))
	if err := WriteSHA256File(dst, digest); err != nil {
		return "", 0, err
	}
	return digest, n, nil
}

// WriteSHA256File writes "<digest>  <basename>\n" next to targetPath.
func WriteSHA256File(targetPath, digest string) error {
	line := fmt.Sprintf("%s  %s\n", digest, filepath.Base(targetPath))
	return os.WriteFile(targetPath+".sha256", []byte(line), 0o644)
}

// HashFile computes the SHA-256 hex digest of a file.
func HashFile(path string) (string, int64, error) {
	f, err := os.Open(path)
	if err != nil {
		return "", 0, err
	}
	defer f.Close()
	h := sha256.New()
	n, err := io.Copy(h, f)
	if err != nil {
		return "", 0, err
	}
	return hex.EncodeToString(h.Sum(nil)), n, nil
}

// FindExistingBinary searches dist/ and target/{release,debug}/ for a compiled Rust dialtone binary.
func FindExistingBinary(repoRoot, binaryName string) string {
	exe := binaryName + ExeSuffix()
	candidates := []string{
		filepath.Join(repoRoot, "dist", exe),
		filepath.Join(repoRoot, "dist", PlatformAssetName(binaryName)),
		filepath.Join(repoRoot, "target", "release", exe),
		filepath.Join(repoRoot, "target", "debug", exe),
	}
	for _, p := range candidates {
		if info, err := os.Stat(p); err == nil && !info.IsDir() {
			return p
		}
	}
	return ""
}

// PickLoopbackAddr validates or allocates a 127.0.0.1:<port> address.
func PickLoopbackAddr(requested string) (string, error) {
	requested = strings.TrimSpace(requested)
	if requested == "" || requested == "127.0.0.1:0" {
		ln, err := net.Listen("tcp", "127.0.0.1:0")
		if err != nil {
			return "", fmt.Errorf("allocate loopback port: %w", err)
		}
		addr := ln.Addr().String()
		_ = ln.Close()
		return addr, nil
	}
	host, port, err := net.SplitHostPort(requested)
	if err != nil {
		return "", fmt.Errorf("invalid listen address %q: %w", requested, err)
	}
	if host != "127.0.0.1" && host != "localhost" && host != "::1" {
		return "", fmt.Errorf("dev/serve only binds loopback addresses (got %q)", requested)
	}
	if port == "0" {
		ln, err := net.Listen("tcp", net.JoinHostPort(host, "0"))
		if err != nil {
			return "", fmt.Errorf("allocate loopback port: %w", err)
		}
		addr := ln.Addr().String()
		_ = ln.Close()
		return addr, nil
	}
	return requested, nil
}

// WaitHTTPReady polls url until it returns HTTP 200 or ctx expires.
func WaitHTTPReady(ctx context.Context, url string) error {
	client := &http.Client{Timeout: 2 * time.Second}
	ticker := time.NewTicker(150 * time.Millisecond)
	defer ticker.Stop()
	var lastErr error
	for {
		req, err := http.NewRequestWithContext(ctx, http.MethodGet, url, nil)
		if err != nil {
			return err
		}
		resp, err := client.Do(req)
		if err == nil {
			_ = resp.Body.Close()
			if resp.StatusCode == http.StatusOK {
				return nil
			}
			lastErr = fmt.Errorf("HTTP %d from %s", resp.StatusCode, url)
		} else {
			lastErr = err
		}
		select {
		case <-ctx.Done():
			if lastErr != nil {
				return fmt.Errorf("timed out waiting for %s: %w", url, lastErr)
			}
			return ctx.Err()
		case <-ticker.C:
		}
	}
}

func toolCandidates(dir, name string) []string {
	if runtime.GOOS == "windows" {
		if strings.HasSuffix(strings.ToLower(name), ".exe") {
			return []string{filepath.Join(dir, name)}
		}
		return []string{
			filepath.Join(dir, name+".exe"),
			filepath.Join(dir, name+".cmd"),
			filepath.Join(dir, name+".bat"),
			filepath.Join(dir, name),
		}
	}
	return []string{filepath.Join(dir, name)}
}

func dedupeStrings(in []string) []string {
	seen := make(map[string]struct{}, len(in))
	out := make([]string, 0, len(in))
	for _, s := range in {
		if s == "" {
			continue
		}
		if _, ok := seen[s]; ok {
			continue
		}
		seen[s] = struct{}{}
		out = append(out, s)
	}
	return out
}

func firstNonEmptyLine(s string) string {
	for _, line := range strings.Split(strings.ReplaceAll(s, "\r\n", "\n"), "\n") {
		if t := strings.TrimSpace(line); t != "" {
			return t
		}
	}
	return ""
}
