package applogs

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"time"
)

// BlobShareResult represents the JSON response from `dialtone blob share`.
type BlobShareResult struct {
	Status         string `json:"status"`
	Node           string `json:"node"`
	Digest         string `json:"digest"`
	Blake3Hash     string `json:"blake3_hash"`
	Bytes          int64  `json:"bytes"`
	ProviderNodeID string `json:"provider_node_id"`
	TicketURI      string `json:"ticket_uri"`
}

// BlobPullResult represents the JSON response from `dialtone blob pull`.
type BlobPullResult struct {
	Digest           string `json:"digest"`
	Blake3Hash       string `json:"blake3_hash"`
	ProviderNodeID   string `json:"provider_node_id"`
	TicketURI        string `json:"ticket_uri"`
	Bytes            int64  `json:"bytes"`
	TransferredBytes int64  `json:"transferred_bytes"`
	Method           string `json:"method"`
}

// BlobClient abstracts dialtone blob operations for production CLI usage and unit testing.
type BlobClient interface {
	Share(ctx context.Context, filePath string) (BlobShareResult, error)
	Pull(ctx context.Context, ticketURI string) (BlobPullResult, error)
	Read(ctx context.Context, digest string) ([]byte, error)
}

// CLIBlobClient invokes the local `dialtone` binary for blob share/pull and reads
// content-addressed blob bytes from the local loopback daemon HTTP API.
type CLIBlobClient struct {
	DialtoneBin string
	ListenAddr  string
	ExecRunner  func(ctx context.Context, dialtoneBin string, args []string, stdout, stderr io.Writer) error
	HTTPClient  *http.Client
}

// NewCLIBlobClient constructs a CLIBlobClient configured from env and optional overrides.
func NewCLIBlobClient(env Env, dialtoneBin string, execRunner func(ctx context.Context, dialtoneBin string, args []string, stdout, stderr io.Writer) error) *CLIBlobClient {
	if dialtoneBin == "" {
		dialtoneBin = resolveDialtoneBinary()
	}
	if execRunner == nil {
		execRunner = defaultExecRunner
	}
	return &CLIBlobClient{
		DialtoneBin: dialtoneBin,
		ListenAddr:  ResolveListenAddr(env),
		ExecRunner:  execRunner,
		HTTPClient:  &http.Client{Timeout: 30 * time.Second},
	}
}

func (c *CLIBlobClient) Share(ctx context.Context, filePath string) (BlobShareResult, error) {
	var stdout, stderr bytes.Buffer
	err := c.ExecRunner(ctx, c.DialtoneBin, []string{"blob", "share", filePath}, &stdout, &stderr)
	if err != nil {
		msg := strings.TrimSpace(stderr.String())
		if msg == "" {
			msg = strings.TrimSpace(stdout.String())
		}
		return BlobShareResult{}, fmt.Errorf("dialtone blob share failed: %w (%s)", err, msg)
	}
	var res BlobShareResult
	if err := json.Unmarshal(bytes.TrimSpace(stdout.Bytes()), &res); err != nil {
		return BlobShareResult{}, fmt.Errorf("parse dialtone blob share output: %w", err)
	}
	if res.TicketURI == "" && res.Digest == "" {
		return BlobShareResult{}, fmt.Errorf("dialtone blob share returned empty ticket and digest")
	}
	return res, nil
}

func (c *CLIBlobClient) Pull(ctx context.Context, ticketURI string) (BlobPullResult, error) {
	var stdout, stderr bytes.Buffer
	err := c.ExecRunner(ctx, c.DialtoneBin, []string{"blob", "pull", ticketURI}, &stdout, &stderr)
	if err != nil {
		msg := strings.TrimSpace(stderr.String())
		if msg == "" {
			msg = strings.TrimSpace(stdout.String())
		}
		return BlobPullResult{}, fmt.Errorf("dialtone blob pull failed: %w (%s)", err, msg)
	}
	var res BlobPullResult
	if err := json.Unmarshal(bytes.TrimSpace(stdout.Bytes()), &res); err != nil {
		return BlobPullResult{}, fmt.Errorf("parse dialtone blob pull output: %w", err)
	}
	if res.Digest == "" {
		res.Digest = DigestFromTicketURI(ticketURI)
	}
	return res, nil
}

func (c *CLIBlobClient) Read(ctx context.Context, digest string) ([]byte, error) {
	normDigest, hexHash, err := NormalizeSHA256Digest(digest)
	if err != nil {
		return nil, err
	}
	baseURL, err := loopbackBaseURL(c.ListenAddr)
	if err != nil {
		return nil, err
	}
	endpoint := baseURL + "/api/blob?digest=" + url.QueryEscape(normDigest)
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, endpoint, nil)
	if err != nil {
		return nil, fmt.Errorf("build blob read request: %w", err)
	}
	client := c.HTTPClient
	if client == nil {
		client = &http.Client{Timeout: 30 * time.Second}
	}
	resp, err := client.Do(req)
	if err != nil {
		return nil, fmt.Errorf("read blob %s from local daemon (%s): %w", normDigest, baseURL, err)
	}
	defer resp.Body.Close()

	// Cap read at 64 MiB to avoid runaway memory usage.
	body, err := io.ReadAll(io.LimitReader(resp.Body, 64<<20))
	if err != nil {
		return nil, fmt.Errorf("read blob response body: %w", err)
	}
	if resp.StatusCode != http.StatusOK {
		return nil, fmt.Errorf("local daemon returned HTTP %d for blob %s: %s", resp.StatusCode, normDigest, strings.TrimSpace(string(body)))
	}
	sum := sha256.Sum256(body)
	observed := hex.EncodeToString(sum[:])
	if observed != hexHash {
		return nil, fmt.Errorf("blob digest mismatch: expected %s, got %s", hexHash, observed)
	}
	return body, nil
}

// NormalizeSHA256Digest normalizes either "<64-hex>" or "sha256:<64-hex>" into
// ("sha256:<64-hex>", "<64-hex>", nil).
func NormalizeSHA256Digest(raw string) (string, string, error) {
	s := strings.ToLower(strings.TrimSpace(raw))
	s = strings.TrimPrefix(s, "sha256:")
	if len(s) != 64 {
		return "", "", fmt.Errorf("invalid sha256 digest %q (expected 64 hex chars)", raw)
	}
	if _, err := hex.DecodeString(s); err != nil {
		return "", "", fmt.Errorf("invalid sha256 digest %q: %w", raw, err)
	}
	return "sha256:" + s, s, nil
}

// DigestFromTicketURI extracts the `#sha256:...` fragment from an iroh-blobs ticket URI if present.
func DigestFromTicketURI(ticketURI string) string {
	idx := strings.Index(ticketURI, "#")
	if idx < 0 || idx+1 >= len(ticketURI) {
		return ""
	}
	frag := strings.TrimSpace(ticketURI[idx+1:])
	if norm, _, err := NormalizeSHA256Digest(frag); err == nil {
		return norm
	}
	return ""
}

func loopbackBaseURL(listenAddr string) (string, error) {
	addr := strings.TrimSpace(listenAddr)
	if addr == "" {
		addr = "127.0.0.1:8788"
	}
	if !strings.HasPrefix(addr, "http://") && !strings.HasPrefix(addr, "https://") {
		addr = "http://" + addr
	}
	parsed, err := url.Parse(addr)
	if err != nil {
		return "", fmt.Errorf("invalid dialtone listen address %q: %w", listenAddr, err)
	}
	host := parsed.Hostname()
	if host != "localhost" && host != "127.0.0.1" && host != "::1" {
		ip := net.ParseIP(host)
		if ip == nil || !ip.IsLoopback() {
			return "", fmt.Errorf("refusing non-loopback dialtone API address %q", listenAddr)
		}
	}
	return strings.TrimRight(parsed.String(), "/"), nil
}

type dialtonePublicConfig struct {
	NodeName   string `json:"node_name"`
	ListenAddr string `json:"listen_addr"`
}

func readDialtonePublicConfig(env Env) dialtonePublicConfig {
	var cfg dialtonePublicConfig
	if env.HomeDir == "" {
		return cfg
	}
	p := filepath.Join(env.HomeDir, ".dialtone", "config.json")
	data, err := os.ReadFile(p)
	if err != nil {
		return cfg
	}
	_ = json.Unmarshal(data, &cfg)
	return cfg
}

// ResolveHostName returns the dialtone node_name from ~/.dialtone/config.json if set,
// falling back to os.Hostname().
func ResolveHostName(env Env) string {
	cfg := readDialtonePublicConfig(env)
	if name := strings.TrimSpace(cfg.NodeName); name != "" {
		return name
	}
	if host, err := os.Hostname(); err == nil && strings.TrimSpace(host) != "" {
		return strings.TrimSpace(host)
	}
	return "unknown"
}

// ResolveListenAddr returns the local daemon HTTP listen address from ~/.dialtone/config.json,
// falling back to 127.0.0.1:8788.
func ResolveListenAddr(env Env) string {
	cfg := readDialtonePublicConfig(env)
	if addr := strings.TrimSpace(cfg.ListenAddr); addr != "" {
		return addr
	}
	return "127.0.0.1:8788"
}
