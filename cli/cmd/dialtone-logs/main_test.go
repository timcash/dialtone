package main

import (
	"bytes"
	"context"
	"strings"
	"testing"

	"github.com/timcash/dialtone/cli/internal/applogs"
)

func TestDialtoneLogsSubcommandParsing(t *testing.T) {
	opts, err := applogs.ParseArgs([]string{"capture", "--apps", "claude,agy", "-n", "200", "--dry-run"})
	if err != nil {
		t.Fatalf("ParseArgs capture failed: %v", err)
	}
	if opts.Command != "capture" || opts.Capture.Apps != "claude,agy" || opts.Capture.Lines != 200 || !opts.Capture.DryRun {
		t.Fatalf("unexpected capture opts: %+v", opts)
	}

	var out, errBuf bytes.Buffer
	helpOpts, err := applogs.ParseArgs([]string{"--help"})
	if err != nil {
		t.Fatalf("ParseArgs --help failed: %v", err)
	}
	if code := applogs.Run(context.Background(), applogs.DefaultEnv(), helpOpts, &out, &errBuf); code != 0 {
		t.Fatalf("--help exited %d stderr=%s", code, errBuf.String())
	}
	for _, want := range []string{"agent", "capture", "query", "fetch", "index publish", "index import"} {
		if !strings.Contains(out.String(), want) {
			t.Fatalf("--help output missing %q:\n%s", want, out.String())
		}
	}

	agentOpts, err := applogs.ParseArgs([]string{"agent", "--since", "5m", "--node", "node-a,node-b", "--app", "agy", "--grep", "err", "-n", "10", "--json"})
	if err != nil {
		t.Fatalf("ParseArgs agent failed: %v", err)
	}
	if agentOpts.Command != "agent" || agentOpts.Agent.Since != "5m" || agentOpts.Agent.Lines != 10 || !agentOpts.Agent.JSON {
		t.Fatalf("unexpected agent opts: %+v", agentOpts)
	}
}
