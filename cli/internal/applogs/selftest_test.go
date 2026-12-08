package applogs

import (
	"bytes"
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"testing"
)

func TestLogsSelfTestAndDoctor(t *testing.T) {
	// Ensure no ambient secret vars interfere with clean-env test
	for _, k := range []string{
		"DIALTONE_SECRET",
		"DIALTONE_SECRET_KEY",
		"DIALTONE_GATEWAY_TOKEN",
		"MESH_ORIGIN_TOKEN",
		"CLOUDFLARE_API_TOKEN",
		"GITHUB_TOKEN",
		"OPENAI_API_KEY",
		"ANTHROPIC_API_KEY",
	} {
		t.Setenv(k, "")
	}

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/api/plugins" {
			http.NotFound(w, r)
			return
		}
		_, _ = w.Write([]byte(`{"plugins":[{"verified":true,"manifest":{"name":"logs","blob_digest":"sha256:1111111111111111111111111111111111111111111111111111111111111111"}}]}`))
	}))
	defer srv.Close()

	// 1. Clean env + verified daemon -> exit 0
	opts, err := ParseArgs([]string{"test", "--json", "--api", srv.URL})
	if err != nil {
		t.Fatal(err)
	}
	var out, errBuf bytes.Buffer
	if code := Run(context.Background(), DefaultEnv(), opts, &out, &errBuf); code != 0 {
		t.Fatalf("logs test --json exit=%d stdout=%s stderr=%s", code, out.String(), errBuf.String())
	}
	var rep pluginTestReport
	if err := json.Unmarshal(out.Bytes(), &rep); err != nil {
		t.Fatalf("unmarshal report: %v\n%s", err, out.String())
	}
	if rep.Schema != pluginTestSchema || !rep.OK || rep.Plugin != "logs" || rep.Summary.Pass != 4 || rep.Summary.Fail != 0 {
		t.Fatalf("unexpected report: %+v", rep)
	}

	// 2. --offline skips daemon check -> exit 0
	out.Reset()
	errBuf.Reset()
	offOpts, err := ParseArgs([]string{"test", "--json", "--offline"})
	if err != nil {
		t.Fatal(err)
	}
	if code := Run(context.Background(), DefaultEnv(), offOpts, &out, &errBuf); code != 0 {
		t.Fatalf("logs test --offline exit=%d stdout=%s", code, out.String())
	}
	var offRep pluginTestReport
	if err := json.Unmarshal(out.Bytes(), &offRep); err != nil {
		t.Fatal(err)
	}
	if !offRep.OK || offRep.Summary.Skip != 1 {
		t.Fatalf("expected 1 skipped check in offline mode: %+v", offRep)
	}

	// 3. Unreachable daemon -> exit 3 (host precondition missing)
	out.Reset()
	errBuf.Reset()
	badOpts, err := ParseArgs([]string{"test", "--json", "--api", "http://127.0.0.1:1"})
	if err != nil {
		t.Fatal(err)
	}
	if code := Run(context.Background(), DefaultEnv(), badOpts, &out, &errBuf); code != 3 {
		t.Fatalf("expected exit 3 when daemon unreachable, got %d stdout=%s", code, out.String())
	}

	// 4. Doctor --json -> exit 0
	out.Reset()
	errBuf.Reset()
	docOpts, err := ParseArgs([]string{"doctor", "--json", "--api", srv.URL})
	if err != nil {
		t.Fatal(err)
	}
	if code := Run(context.Background(), DefaultEnv(), docOpts, &out, &errBuf); code != 0 {
		t.Fatalf("logs doctor --json exit=%d stdout=%s stderr=%s", code, out.String(), errBuf.String())
	}

	// 5. Leaked DIALTONE_SECRET -> exit 1
	t.Setenv("DIALTONE_SECRET", "dt-ShouldNeverLeakToLogsPlugin2026!")
	out.Reset()
	errBuf.Reset()
	if code := Run(context.Background(), DefaultEnv(), opts, &out, &errBuf); code != 1 {
		t.Fatalf("expected exit 1 on leaked secret, got %d stdout=%s", code, out.String())
	}
}
