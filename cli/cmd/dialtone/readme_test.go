package main

import (
	"bytes"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"testing"
)

func TestREADMEVersionCapabilitiesAndHelpMatch(t *testing.T) {
	cfg := ensureRuntimeBinary(t)

	readmeBytes, err := os.ReadFile(filepath.Join(cfg.RepoRoot, "README.md"))
	if err != nil {
		t.Fatalf("read README.md: %v", err)
	}
	readme := string(readmeBytes)

	if strings.Contains(readme, "\u2014") {
		t.Fatalf("README.md must not contain em-dash characters")
	}

	// README.md must contain no version numbers (v0.x, vX.Y.Z, or standalone X.Y.Z; ignore IPv4 127.0.0.1).
	scrubbedIPs := strings.ReplaceAll(readme, "127.0.0.1", "LOCALHOST")
	if re := regexp.MustCompile(`\bv[0-9]+\.[0-9]+`); re.MatchString(scrubbedIPs) {
		t.Fatalf("README.md must not contain version tags: %q", re.FindString(scrubbedIPs))
	}
	if re := regexp.MustCompile(`\b[0-9]+\.[0-9]+\.[0-9]+\b`); re.MatchString(scrubbedIPs) {
		t.Fatalf("README.md must not contain semver version strings: %q", re.FindString(scrubbedIPs))
	}
	if !strings.Contains(strings.ToLower(readme), "latest") {
		t.Fatalf("README.md install section must describe installing the latest release")
	}

	// Rust runtime must support --version and version and report dialtone.json's runtime_version.
	for _, flag := range []string{"--version", "version"} {
		code, vOut, vErr := runRuntimeBin(t, cfg, flag)
		if code != 0 {
			t.Fatalf("runtime %s exit=%d stderr=%s", flag, code, vErr)
		}
		if !strings.Contains(vOut, cfg.Manifest.RuntimeVersion) {
			t.Fatalf("runtime %s output %q does not contain runtime_version %q", flag, vOut, cfg.Manifest.RuntimeVersion)
		}
	}

	// Capture live Go CLI --help and Rust runtime --help from the branch build.
	var goHelpOut, goHelpErr bytes.Buffer
	if code := Execute([]string{"--help"}, &goHelpOut, &goHelpErr); code != 0 {
		t.Fatalf("go CLI --help exit=%d stderr=%s", code, goHelpErr.String())
	}
	goHelp := goHelpOut.String()

	code, rtHelp, rtHelpErr := runRuntimeBin(t, cfg, "--help")
	if code != 0 {
		t.Fatalf("runtime --help exit=%d stderr=%s", code, rtHelpErr)
	}

	// Required capability topics that must match src/ and cli/.
	requiredTopics := []struct {
		label  string
		needle string
	}{
		{"development principles heading", "## Development Principles"},
		{"plugin test principle", "dialtone <plugin> test"},
		{"capabilities heading", "## 2. Capabilities"},
		{"signed channel manifests", "dialtone.channel.manifest.v1"},
		{"channel log", "dialtone/channel-log/v1"},
		{"shell plugin", "dialtone/shell/1"},
		{"plugin manifest schema", "dialtone.plugin.v1"},
		{"plugin self-test schema", "dialtone.plugin.test.v1"},
		{"plugin template reference", "timcash/template"},
		{"agent self-test example", "dialtone agent test --json"},
		{"logs self-test example", "dialtone logs test --json"},
		{"gateway listener flag", "--gateway-listen"},
		{"gateway token flag", "--gateway-token"},
		{"gateway sanitized state", "/api/state"},
		{"self-update manifest", "dialtone-release.json"},
		{"self-update schema", "dialtone.release.v1"},
		{"self-update opt-out", "DIALTONE_AUTO_UPDATE=0"},
		{"channel blob ACL", "ChannelBlobsProtocol"},
		{"direct QUIC links", "dialtone/link/1"},
		{"remote exec", "dialtone/exec/1"},
		{"login daemon", "dialtone daemon"},
		{"stuck update repair section", "Repairing a stuck update"},
		{"repair update command", "./dist/dialtone-cli repair update --node <name>"},
	}
	for _, topic := range requiredTopics {
		if !strings.Contains(readme, topic.needle) {
			t.Fatalf("README.md missing %s (%q)", topic.label, topic.needle)
		}
	}

	// Extract every documented CLI command invocation and verify it appears in --help.
	goCommands := map[string]bool{}
	for _, line := range strings.Split(goHelp, "\n") {
		fields := strings.Fields(line)
		if len(fields) >= 2 && strings.HasPrefix(line, "  ") && !strings.HasPrefix(fields[0], "-") {
			if fields[0] != "dialtone" {
				goCommands[fields[0]] = true
			}
		}
	}

	rtActions := map[string]bool{}
	inActions := false
	for _, line := range strings.Split(rtHelp, "\n") {
		if strings.TrimSpace(line) == "actions:" {
			inActions = true
			continue
		}
		if strings.TrimSpace(line) == "flags:" {
			inActions = false
			continue
		}
		if !inActions || !strings.HasPrefix(line, "  ") || strings.HasPrefix(line, "                           ") {
			continue
		}
		fields := strings.Fields(line)
		if len(fields) == 0 {
			continue
		}
		tok := fields[0]
		if strings.HasPrefix(tok, "<") {
			continue
		}
		rtActions[tok] = true
	}

	// Every Go CLI command in --help must be documented in README.
	for cmd := range goCommands {
		if !strings.Contains(readme, "dialtone "+cmd) && !strings.Contains(readme, "dialtone-cli "+cmd) {
			t.Fatalf("Go CLI command %q from --help is not documented in README.md", cmd)
		}
	}

	// Every runtime action in --help must be documented in README.
	for action := range rtActions {
		if !strings.Contains(readme, action) {
			t.Fatalf("runtime action %q from --help is not documented in README.md", action)
		}
	}

	// Every command shown in README fenced shell blocks using ./dist/dialtone-cli or dialtone
	// must appear in Go CLI --help or runtime --help (or be a documented plugin dispatch).
	allowedPlugins := map[string]bool{
		"task": true, "agent": true, "autoscreen": true, "shell": true, "logs": true,
		"template": true, "loop": true, "reconstruction": true,
		"robot": true, "video": true, "video-view": true,
	}
	reGoCLI := regexp.MustCompile(`(?m)^\s*(?:\./dist/dialtone-cli|go -C cli run \./cmd/dialtone)\s+([a-z0-9-]+)`)
	for _, m := range reGoCLI.FindAllStringSubmatch(readme, -1) {
		cmd := m[1]
		if cmd == "--help" || cmd == "-h" {
			continue
		}
		if !goCommands[cmd] {
			t.Fatalf("README.md shows Go CLI command %q not present in Go CLI --help", cmd)
		}
	}

	reRuntimePass := regexp.MustCompile(`(?m)(?:\./dist/dialtone-cli runtime --)\s+([a-z0-9-]+)`)
	for _, m := range reRuntimePass.FindAllStringSubmatch(readme, -1) {
		action := m[1]
		if action == "--help" || action == "-h" {
			continue
		}
		if !rtActions[action] && !allowedPlugins[action] {
			t.Fatalf("README.md shows runtime command %q not present in runtime --help", action)
		}
	}

	reDirectRT := regexp.MustCompile(`(?m)^dialtone\s+([a-z0-9-]+)`)
	for _, m := range reDirectRT.FindAllStringSubmatch(readme, -1) {
		action := m[1]
		if action == "--help" || action == "-h" || action == "runtime" {
			continue
		}
		if !rtActions[action] && !goCommands[action] && !allowedPlugins[action] {
			t.Fatalf("README.md shows command 'dialtone %s' not present in --help", action)
		}
	}
}
