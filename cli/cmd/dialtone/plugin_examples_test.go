package main

import (
	"bytes"
	"encoding/json"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"runtime"
	"strings"
	"testing"

	"github.com/timcash/dialtone/cli/internal/config"
	rt "github.com/timcash/dialtone/cli/internal/runtime"
)

func pickUnusedLoopbackAddr(t *testing.T) string {
	t.Helper()
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("listen ephemeral loopback port: %v", err)
	}
	addr := ln.Addr().String()
	_ = ln.Close()
	return addr
}

func ensureRuntimeBinary(t *testing.T) *config.Config {
	t.Helper()
	cfg, err := config.Load(".")
	if err != nil {
		t.Fatalf("load config: %v", err)
	}
	if rt.FindExistingBinary(cfg.RepoRoot, cfg.Manifest.RuntimeBinary) == "" {
		var out, errBuf bytes.Buffer
		if code := Execute([]string{"build", "--profile", "debug"}, &out, &errBuf); code != 0 {
			t.Fatalf("dialtone build --profile debug failed (exit=%d)\nstdout:\n%s\nstderr:\n%s", code, out.String(), errBuf.String())
		}
	}
	return cfg
}

func TestCLIHelpAndVersionMatchRepo(t *testing.T) {
	cfg, err := config.Load(".")
	if err != nil {
		t.Fatalf("load config: %v", err)
	}

	var out, errBuf bytes.Buffer
	if code := Execute([]string{"--help"}, &out, &errBuf); code != 0 {
		t.Fatalf("--help exit=%d stderr=%s", code, errBuf.String())
	}
	helpText := out.String()
	if strings.Contains(strings.ToLower(helpText), "template") {
		t.Fatalf("CLI --help must not mention template: %s", helpText)
	}
	for _, cmd := range []string{"build", "test", "dev", "serve", "deploy", "auth", "code", "git", "api", "runtime", "version", "help"} {
		if !strings.Contains(helpText, cmd) {
			t.Fatalf("CLI --help missing command %q:\n%s", cmd, helpText)
		}
	}

	out.Reset()
	errBuf.Reset()
	if code := Execute([]string{"version", "--json"}, &out, &errBuf); code != 0 {
		t.Fatalf("version --json exit=%d stderr=%s", code, errBuf.String())
	}
	var m config.Manifest
	if err := json.Unmarshal(out.Bytes(), &m); err != nil {
		t.Fatalf("parse version json: %v", err)
	}

	cargoBytes, err := os.ReadFile(filepath.Join(cfg.RepoRoot, "Cargo.toml"))
	if err != nil {
		t.Fatalf("read Cargo.toml: %v", err)
	}
	re := regexp.MustCompile(`(?m)^version\s*=\s*"([^"]+)"`)
	match := re.FindSubmatch(cargoBytes)
	if len(match) < 2 {
		t.Fatalf("could not find package version in Cargo.toml")
	}
	cargoVersion := string(match[1])
	if m.RuntimeVersion != cargoVersion {
		t.Fatalf("dialtone.json runtime_version=%q does not match Cargo.toml version=%q", m.RuntimeVersion, cargoVersion)
	}
}

func TestPluginExampleShellViaCLI(t *testing.T) {
	ensureRuntimeBinary(t)
	stateDir := t.TempDir()
	listen := pickUnusedLoopbackAddr(t)
	t.Setenv("DIALTONE_STATE_DIR", stateDir)

	var out, errBuf bytes.Buffer
	if code := Execute([]string{"runtime", "--", "channel", "create", "ops", "--allow", "shell,task,agent", "--json"}, &out, &errBuf); code != 0 {
		t.Fatalf("channel create exit=%d stdout=%s stderr=%s", code, out.String(), errBuf.String())
	}

	out.Reset()
	errBuf.Reset()
	if code := Execute([]string{"runtime", "--", "install", "shell", "--listen", listen, "--json"}, &out, &errBuf); code != 0 {
		t.Fatalf("install shell exit=%d stdout=%s stderr=%s", code, out.String(), errBuf.String())
	}
	var installed struct {
		Name       string   `json:"name"`
		Kind       string   `json:"kind"`
		Protocols  []string `json:"protocols"`
		BlobDigest string   `json:"blob_digest"`
	}
	if err := json.Unmarshal(out.Bytes(), &installed); err != nil {
		t.Fatalf("parse install shell output: %v\nraw: %s", err, out.String())
	}
	if installed.Name != "shell" || !strings.HasPrefix(installed.BlobDigest, "sha256:") {
		t.Fatalf("unexpected shell install manifest: %+v", installed)
	}
	hasProtocol := false
	for _, p := range installed.Protocols {
		if p == "dialtone/shell/1" {
			hasProtocol = true
		}
	}
	if !hasProtocol {
		t.Fatalf("expected dialtone/shell/1 protocol, got %v", installed.Protocols)
	}

	out.Reset()
	errBuf.Reset()
	if code := Execute([]string{"runtime", "--", "plugin", "list", "--listen", listen, "--json"}, &out, &errBuf); code != 0 {
		t.Fatalf("plugin list exit=%d stdout=%s stderr=%s", code, out.String(), errBuf.String())
	}
	var listed struct {
		Plugins []struct {
			Verified bool `json:"verified"`
			Manifest struct {
				Name string `json:"name"`
			} `json:"manifest"`
		} `json:"plugins"`
	}
	if err := json.Unmarshal(out.Bytes(), &listed); err != nil {
		t.Fatalf("parse plugin list output: %v\nraw: %s", err, out.String())
	}
	if len(listed.Plugins) != 1 || listed.Plugins[0].Manifest.Name != "shell" || !listed.Plugins[0].Verified {
		t.Fatalf("expected verified shell plugin in list, got: %+v", listed)
	}
}

func TestPluginExampleBinaryBuildInstallAndChannelDispatch(t *testing.T) {
	ensureRuntimeBinary(t)
	goBin, err := rt.LookupTool("go")
	if err != nil {
		t.Fatalf("lookup go tool: %v", err)
	}

	pluginSrcDir := t.TempDir()
	pluginMain := `package main

import (
	"fmt"
	"os"
	"strings"
)

func main() {
	fmt.Printf("PLUGIN=%s\n", os.Getenv("DIALTONE_PLUGIN_NAME"))
	fmt.Printf("CHANNEL_ID=%s\n", os.Getenv("DIALTONE_CHANNEL_ID"))
	fmt.Printf("PLUGIN_KEY=%s\n", os.Getenv("DIALTONE_CHANNEL_PLUGIN_KEY"))
	fmt.Printf("DATA_DIR=%s\n", os.Getenv("DIALTONE_CHANNEL_DATA_DIR"))
	fmt.Printf("SECRET=%s\n", os.Getenv("DIALTONE_SECRET"))
	fmt.Printf("ARGS=%s\n", strings.Join(os.Args[1:], " "))
}
`
	if err := os.WriteFile(filepath.Join(pluginSrcDir, "go.mod"), []byte("module example.com/dialtone-task-sample\n\ngo 1.21\n"), 0o644); err != nil {
		t.Fatalf("write sample plugin go.mod: %v", err)
	}
	if err := os.WriteFile(filepath.Join(pluginSrcDir, "main.go"), []byte(pluginMain), 0o644); err != nil {
		t.Fatalf("write sample plugin main.go: %v", err)
	}

	binName := "dialtone-task"
	if runtime.GOOS == "windows" {
		binName += ".exe"
	}
	builtPlugin := filepath.Join(pluginSrcDir, binName)
	cmd := exec.Command(goBin, "build", "-o", builtPlugin, ".")
	cmd.Dir = pluginSrcDir
	if buildOut, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("build sample plugin binary: %v\n%s", err, string(buildOut))
	}

	stateDir := t.TempDir()
	listen := pickUnusedLoopbackAddr(t)
	t.Setenv("DIALTONE_STATE_DIR", stateDir)
	t.Setenv("DIALTONE_SECRET", "dt-ShouldNeverLeakToDispatchedPlugin2026!")

	var out, errBuf bytes.Buffer
	if code := Execute([]string{"runtime", "--", "channel", "create", "ops", "--allow", "task,shell,agent", "--json"}, &out, &errBuf); code != 0 {
		t.Fatalf("channel create exit=%d stdout=%s stderr=%s", code, out.String(), errBuf.String())
	}
	var created struct {
		ChannelID string `json:"channel_id"`
	}
	if err := json.Unmarshal(out.Bytes(), &created); err != nil {
		t.Fatalf("parse channel create output: %v\nraw: %s", err, out.String())
	}
	if !strings.HasPrefix(created.ChannelID, "ch-") {
		t.Fatalf("expected ch-... channel_id, got %q", created.ChannelID)
	}

	out.Reset()
	errBuf.Reset()
	if code := Execute([]string{"runtime", "--", "install", "task", "--file", builtPlugin, "--listen", listen, "--json"}, &out, &errBuf); code != 0 {
		t.Fatalf("install task --file exit=%d stdout=%s stderr=%s", code, out.String(), errBuf.String())
	}
	var installed struct {
		Name       string `json:"name"`
		Kind       string `json:"kind"`
		BlobDigest string `json:"blob_digest"`
	}
	if err := json.Unmarshal(out.Bytes(), &installed); err != nil {
		t.Fatalf("parse install task output: %v\nraw: %s", err, out.String())
	}
	if installed.Name != "task" || installed.Kind != "blob-binary" || !strings.HasPrefix(installed.BlobDigest, "sha256:") {
		t.Fatalf("unexpected task install manifest: %+v", installed)
	}

	out.Reset()
	errBuf.Reset()
	if code := Execute([]string{"runtime", "--", "plugin", "list", "--listen", listen, "--json"}, &out, &errBuf); code != 0 {
		t.Fatalf("plugin list exit=%d stdout=%s stderr=%s", code, out.String(), errBuf.String())
	}
	if !strings.Contains(out.String(), `"name": "task"`) || !strings.Contains(out.String(), `"verified": true`) {
		t.Fatalf("expected verified task plugin in list:\n%s", out.String())
	}

	out.Reset()
	errBuf.Reset()
	if code := Execute([]string{"runtime", "--", "task", "status", "--json"}, &out, &errBuf); code != 0 {
		t.Fatalf("dispatch task plugin exit=%d\nstdout:\n%s\nstderr:\n%s", code, out.String(), errBuf.String())
	}
	dispatched := out.String()
	if !strings.Contains(dispatched, "PLUGIN=task") {
		t.Fatalf("missing DIALTONE_PLUGIN_NAME in dispatched output:\n%s", dispatched)
	}
	if !strings.Contains(dispatched, "CHANNEL_ID="+created.ChannelID) {
		t.Fatalf("missing DIALTONE_CHANNEL_ID=%s in dispatched output:\n%s", created.ChannelID, dispatched)
	}
	if strings.Contains(dispatched, "ShouldNeverLeak") {
		t.Fatalf("raw DIALTONE_SECRET leaked to dispatched plugin:\n%s", dispatched)
	}
	if !strings.Contains(dispatched, "ARGS=status --json") {
		t.Fatalf("plugin args not forwarded cleanly:\n%s", dispatched)
	}
	if !regexp.MustCompile(`PLUGIN_KEY=[0-9a-f]{64}`).MatchString(dispatched) {
		t.Fatalf("expected 64-hex DIALTONE_CHANNEL_PLUGIN_KEY:\n%s", dispatched)
	}
	expectedDataSuffix := filepath.ToSlash(filepath.Join("channels", created.ChannelID, "data", "task"))
	if !strings.Contains(filepath.ToSlash(dispatched), expectedDataSuffix) {
		t.Fatalf("expected DIALTONE_CHANNEL_DATA_DIR containing %s:\n%s", expectedDataSuffix, dispatched)
	}
}
