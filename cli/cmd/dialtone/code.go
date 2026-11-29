package main

import (
	"archive/tar"
	"compress/gzip"
	"context"
	"encoding/json"
	"flag"
	"fmt"
	"html"
	"io"
	"net"
	"net/http"
	"os"
	"os/signal"
	"path"
	"path/filepath"
	"sort"
	"strings"
	"syscall"
	"time"

	"github.com/timcash/dialtone/cli/internal/config"
	rt "github.com/timcash/dialtone/cli/internal/runtime"
)

type codePackageReport struct {
	Schema    string `json:"schema"`
	Path      string `json:"path"`
	Archive   string `json:"archive"`
	SHA256    string `json:"sha256"`
	Bytes     int64  `json:"bytes"`
	FileCount int    `json:"file_count"`
}

func runCode(cfg *config.Config, args []string, stdout, _ io.Writer) error {
	if !cfg.Manifest.HasSite {
		_, _ = fmt.Fprintln(stdout, "n.a. (repo has no site)")
		return nil
	}
	sub := "package"
	rest := args
	if len(args) > 0 && !strings.HasPrefix(args[0], "-") {
		sub = args[0]
		rest = args[1:]
	}
	switch sub {
	case "package", "pack":
		return runCodePackage(cfg, rest, stdout)
	case "serve":
		return runCodeServe(cfg, rest, stdout)
	default:
		return fmt.Errorf("unknown code subcommand %q (expected package or serve)", sub)
	}
}

func runCodePackage(cfg *config.Config, args []string, stdout io.Writer) error {
	fs := flag.NewFlagSet("code package", flag.ContinueOnError)
	fs.SetOutput(io.Discard)
	asJSON := fs.Bool("json", false, "output JSON summary")
	outPath := fs.String("out", "", "output archive path (default dist/code.tar.gz)")
	if err := fs.Parse(args); err != nil {
		return err
	}

	files, err := collectPublicSourceFiles(cfg.RepoRoot)
	if err != nil {
		return err
	}

	archivePath := *outPath
	if archivePath == "" {
		archivePath = filepath.Join(cfg.DistDir(), "code.tar.gz")
	}
	if err := os.MkdirAll(filepath.Dir(archivePath), 0o755); err != nil {
		return fmt.Errorf("create output directory: %w", err)
	}

	if err := writeCodeArchive(cfg.RepoRoot, archivePath, files); err != nil {
		return err
	}
	digest, size, err := rt.HashFile(archivePath)
	if err != nil {
		return err
	}
	if err := rt.WriteSHA256File(archivePath, digest); err != nil {
		return err
	}

	relArchive := archivePath
	if r, err := filepath.Rel(cfg.RepoRoot, archivePath); err == nil {
		relArchive = filepath.ToSlash(r)
	}

	report := codePackageReport{
		Schema:    "dialtone.code.v1",
		Path:      "/code",
		Archive:   relArchive,
		SHA256:    digest,
		Bytes:     size,
		FileCount: len(files),
	}

	if *asJSON {
		enc := json.NewEncoder(stdout)
		enc.SetIndent("", "  ")
		return enc.Encode(report)
	}
	_, _ = fmt.Fprintf(stdout, "packaged %d source files for /code -> %s (%d bytes, sha256=%s)\n", report.FileCount, report.Archive, report.Bytes, report.SHA256)
	_, _ = fmt.Fprintf(stdout, "hint: run 'dialtone code serve' to serve /code over loopback HTTP\n")
	return nil
}

func runCodeServe(cfg *config.Config, args []string, stdout io.Writer) error {
	fs := flag.NewFlagSet("code serve", flag.ContinueOnError)
	fs.SetOutput(io.Discard)
	listen := fs.String("listen", "127.0.0.1:0", "loopback listen address")
	duration := fs.Duration("duration", 0, "optional auto-shutdown duration")
	if err := fs.Parse(args); err != nil {
		return err
	}

	addr, err := rt.PickLoopbackAddr(*listen)
	if err != nil {
		return err
	}
	files, err := collectPublicSourceFiles(cfg.RepoRoot)
	if err != nil {
		return err
	}

	handler := newCodeHandler(cfg.RepoRoot, files)
	ln, err := net.Listen("tcp", addr)
	if err != nil {
		return fmt.Errorf("listen %s: %w", addr, err)
	}
	srv := &http.Server{
		Handler:           handler,
		ReadHeaderTimeout: 5 * time.Second,
	}

	errCh := make(chan error, 1)
	go func() {
		if err := srv.Serve(ln); err != nil && err != http.ErrServerClosed {
			errCh <- err
		}
		close(errCh)
	}()

	_, _ = fmt.Fprintf(stdout, "serving /code (%d files) on http://%s/code\n", len(files), ln.Addr().String())

	sigCh := make(chan os.Signal, 2)
	signal.Notify(sigCh, os.Interrupt, syscall.SIGTERM)
	defer signal.Stop(sigCh)

	var timerCh <-chan time.Time
	if *duration > 0 {
		t := time.NewTimer(*duration)
		defer t.Stop()
		timerCh = t.C
	}

	select {
	case err := <-errCh:
		return err
	case <-sigCh:
	case <-timerCh:
	}

	shutCtx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	_ = srv.Shutdown(shutCtx)
	_, _ = fmt.Fprintf(stdout, "code server stopped cleanly\n")
	return nil
}

func newCodeHandler(repoRoot string, files []string) http.Handler {
	allowed := make(map[string]struct{}, len(files))
	for _, f := range files {
		allowed[f] = struct{}{}
	}
	mux := http.NewServeMux()
	mux.HandleFunc("/healthz", func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusOK)
		_, _ = io.WriteString(w, "ok\n")
	})
	mux.HandleFunc("/code", func(w http.ResponseWriter, r *http.Request) {
		serveCodeIndex(w, r, files)
	})
	mux.HandleFunc("/code/", func(w http.ResponseWriter, r *http.Request) {
		rel := strings.TrimPrefix(r.URL.Path, "/code/")
		if rel == "" {
			serveCodeIndex(w, r, files)
			return
		}
		cleaned := strings.TrimPrefix(path.Clean("/"+rel), "/")
		if _, ok := allowed[cleaned]; !ok {
			http.NotFound(w, r)
			return
		}
		full := filepath.Join(repoRoot, filepath.FromSlash(cleaned))
		w.Header().Set("Content-Type", "text/plain; charset=utf-8")
		w.Header().Set("X-Content-Type-Options", "nosniff")
		http.ServeFile(w, r, full)
	})
	return mux
}

func serveCodeIndex(w http.ResponseWriter, r *http.Request, files []string) {
	if r.URL.Query().Get("format") == "json" || strings.Contains(r.Header.Get("Accept"), "application/json") {
		w.Header().Set("Content-Type", "application/json; charset=utf-8")
		_ = json.NewEncoder(w).Encode(map[string]any{
			"path":  "/code",
			"count": len(files),
			"files": files,
		})
		return
	}
	w.Header().Set("Content-Type", "text/html; charset=utf-8")
	var b strings.Builder
	b.WriteString("<!doctype html><html><head><meta charset=\"utf-8\"><title>/code</title></head><body><h1>/code</h1><ul>")
	for _, f := range files {
		esc := html.EscapeString(f)
		b.WriteString("<li><a href=\"/code/")
		b.WriteString(esc)
		b.WriteString("\">")
		b.WriteString(esc)
		b.WriteString("</a></li>")
	}
	b.WriteString("</ul></body></html>\n")
	_, _ = io.WriteString(w, b.String())
}

func collectPublicSourceFiles(repoRoot string) ([]string, error) {
	if gitBin, err := rt.LookupTool("git"); err == nil {
		ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
		res, runErr := rt.RunCommand(ctx, repoRoot, nil, nil, gitBin, "ls-files")
		cancel()
		if runErr == nil && res.ExitCode == 0 {
			var files []string
			for _, line := range strings.Split(strings.ReplaceAll(res.Output, "\r\n", "\n"), "\n") {
				rel := strings.TrimSpace(line)
				if rel == "" || isExcludedSourcePath(rel) {
					continue
				}
				full := filepath.Join(repoRoot, filepath.FromSlash(rel))
				if info, err := os.Stat(full); err == nil && !info.IsDir() {
					files = append(files, rel)
				}
			}
			sort.Strings(files)
			return files, nil
		}
	}

	var files []string
	err := filepath.WalkDir(repoRoot, func(p string, d os.DirEntry, err error) error {
		if err != nil {
			return err
		}
		rel, err := filepath.Rel(repoRoot, p)
		if err != nil {
			return err
		}
		if rel == "." {
			return nil
		}
		slash := filepath.ToSlash(rel)
		if d.IsDir() {
			if isExcludedDir(slash) {
				return filepath.SkipDir
			}
			return nil
		}
		if !isExcludedSourcePath(slash) {
			files = append(files, slash)
		}
		return nil
	})
	if err != nil {
		return nil, err
	}
	sort.Strings(files)
	return files, nil
}

func isExcludedDir(rel string) bool {
	top := strings.SplitN(rel, "/", 2)[0]
	switch top {
	case ".git", "target", "dist", "logs", ".dialtone", ".dialtone2", "bin":
		return true
	}
	return strings.HasPrefix(top, ".installer-tests-")
}

func isExcludedSourcePath(rel string) bool {
	if isExcludedDir(rel) {
		return true
	}
	lower := strings.ToLower(path.Base(rel))
	for _, suffix := range []string{".key", ".pem", ".secret", ".local.md", ".local.sh", ".local.env"} {
		if strings.HasSuffix(lower, suffix) {
			return true
		}
	}
	if lower == ".env" || strings.HasPrefix(lower, ".env.") {
		return true
	}
	return false
}

func writeCodeArchive(repoRoot, archivePath string, files []string) error {
	f, err := os.Create(archivePath)
	if err != nil {
		return fmt.Errorf("create %s: %w", archivePath, err)
	}
	gz := gzip.NewWriter(f)
	tw := tar.NewWriter(gz)

	for _, rel := range files {
		full := filepath.Join(repoRoot, filepath.FromSlash(rel))
		info, err := os.Stat(full)
		if err != nil {
			_ = tw.Close()
			_ = gz.Close()
			_ = f.Close()
			return err
		}
		hdr := &tar.Header{
			Name:    "code/" + rel,
			Mode:    0o644,
			Size:    info.Size(),
			ModTime: info.ModTime().UTC(),
		}
		if err := tw.WriteHeader(hdr); err != nil {
			_ = tw.Close()
			_ = gz.Close()
			_ = f.Close()
			return err
		}
		in, err := os.Open(full)
		if err != nil {
			_ = tw.Close()
			_ = gz.Close()
			_ = f.Close()
			return err
		}
		_, copyErr := io.Copy(tw, in)
		_ = in.Close()
		if copyErr != nil {
			_ = tw.Close()
			_ = gz.Close()
			_ = f.Close()
			return copyErr
		}
	}

	if err := tw.Close(); err != nil {
		_ = gz.Close()
		_ = f.Close()
		return err
	}
	if err := gz.Close(); err != nil {
		_ = f.Close()
		return err
	}
	return f.Close()
}
