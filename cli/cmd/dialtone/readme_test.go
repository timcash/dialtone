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

	wantTag := "v" + cfg.Manifest.RuntimeVersion
	if !strings.Contains(readme, "Install **"+wantTag+"**") {
		t.Fatalf("README.md must contain Install **%s**", wantTag)
	}

	// No stale v0.5.x install references outside an explicit history/changelog section.
	mainBody := readme
	if idx := strings.Index(strings.ToLower(readme), "\n## changelog"); idx >= 0 {
		mainBody = readme[:idx]
	}
	if re := regexp.MustCompile(`v0\.5\.[0-9]+`); re.MatchString(mainBody) {
		t.Fatalf("README.md contains stale v0.5.x reference outside changelog: %q", re.FindString(mainBody))
	}

	// Capture live Go CLI --help and Rust runtime --help from the branch build.
	var goHelpOut, goHelpErr bytes.Buffer
	if code := Execute([]string{"--help"}, &goHelpOut, &goHelpErr); code != 0 {
		t.Fatalf("go CLI --help exit=%d stderr=%s", code, goHelpErr.String())
	}
	goHelp := goHelpOut.String()

	var rtHelpOut, rtHelpErr bytes.Buffer
	if code := Execute([]string{"runtime", "--", "--help"}, &rtHelpOut, &rtHelpErr); code != 0 {
		t.Fatalf("runtime --help exit=%d stderr=%s", code, rtHelpErr.String())
	}
	rtHelp := rtHelpOut.String()

	// Required capability topics that must match src/ and cli/.
	requiredTopics := []struct {
		label string
		needle string
	}{
		{"capabilities heading", "## 2. Capabilities"},
		{"signed channel manifests", "dialtone.channel.manifest.v1"},
		{"channel log", "dialtone/channel-log/v1"},
		{"task plugin", "dialtone/task/1"},
		{"shell plugin", "dialtone/shell/1"},
		{"agent plugin", "managed_plugins"},
		{"gateway listener flag", "--gateway-listen"},
		{"gateway token flag", "--gateway-token"},
		{"gateway sanitized state", "/api/state"},
		{"self-update manifest", "dialtone-release.json"},
		{"self-update schema", "dialtone.release.v1"},
		{"self-update opt-out", "DIALTONE_AUTO_UPDATE=0"},
		{"channel blob ACL", "ChannelBlobsProtocol"},
		{"direct QUIC links", "dialtone/link/1"},
		{"remote exec", "dialtone/exec/1"},
		{"hardware devices", "dialtone devices"},
		{"login daemon", "dialtone daemon"},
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
	allowedPlugins := map[string]bool{"task": true, "agent": true, "shell": true}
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
