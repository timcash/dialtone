package release

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"time"

	rt "github.com/timcash/dialtone/cli/internal/runtime"
)

const (
	defaultGitHubAPIBase    = "https://api.github.com"
	defaultGitHubUploadBase = "https://uploads.github.com"
)

// ErrReleaseNotFound is returned when no GitHub release exists for a given tag.
var ErrReleaseNotFound = errors.New("github release not found")

// GitHubClient interacts with the GitHub Releases REST API using a bearer token.
type GitHubClient struct {
	APIBaseURL    string
	UploadBaseURL string
	Token         string
	HTTPClient    *http.Client
}

// Release models the subset of a GitHub Release returned by the REST API.
type Release struct {
	ID         int64          `json:"id"`
	TagName    string         `json:"tag_name"`
	Name       string         `json:"name"`
	HTMLURL    string         `json:"html_url"`
	UploadURL  string         `json:"upload_url"`
	Draft      bool           `json:"draft"`
	Prerelease bool           `json:"prerelease"`
	Assets     []ReleaseAsset `json:"assets"`
}

// ReleaseAsset models one asset attached to a GitHub Release.
type ReleaseAsset struct {
	ID                 int64  `json:"id"`
	Name               string `json:"name"`
	BrowserDownloadURL string `json:"browser_download_url"`
}

// CreateReleaseRequest is the payload sent to POST /repos/{owner}/{repo}/releases.
type CreateReleaseRequest struct {
	TagName    string `json:"tag_name"`
	Name       string `json:"name"`
	Body       string `json:"body,omitempty"`
	Draft      bool   `json:"draft"`
	Prerelease bool   `json:"prerelease"`
}

// NewGitHubClient constructs a GitHubClient with sensible defaults.
func NewGitHubClient(token, apiBase, uploadBase string) *GitHubClient {
	if strings.TrimSpace(apiBase) == "" {
		apiBase = defaultGitHubAPIBase
	}
	if strings.TrimSpace(uploadBase) == "" {
		uploadBase = defaultGitHubUploadBase
	}
	return &GitHubClient{
		APIBaseURL:    strings.TrimRight(apiBase, "/"),
		UploadBaseURL: strings.TrimRight(uploadBase, "/"),
		Token:         strings.TrimSpace(token),
		HTTPClient:    &http.Client{Timeout: 5 * time.Minute},
	}
}

// LookupGitHubToken reads a GitHub API token from GITHUB_TOKEN or GH_TOKEN.
// Callers must never print or log the returned token.
func LookupGitHubToken() (token, envVar string) {
	for _, key := range []string{"GITHUB_TOKEN", "GH_TOKEN"} {
		if v := strings.TrimSpace(os.Getenv(key)); v != "" {
			return v, key
		}
	}
	return "", ""
}

// ParseGitHubRepo extracts owner and repo from an "owner/repo" slug or GitHub git remote URL.
// Any embedded URL credentials are stripped before validation or error formatting.
func ParseGitHubRepo(raw string) (owner, repo string, err error) {
	s := strings.TrimSpace(raw)
	if s == "" {
		return "", "", errors.New("github repository is empty")
	}

	// Direct "owner/repo" slug.
	if !strings.Contains(s, "://") && !strings.HasPrefix(s, "git@") {
		parts := strings.Split(strings.Trim(s, "/"), "/")
		if len(parts) == 2 && parts[0] != "" && parts[1] != "" {
			return parts[0], strings.TrimSuffix(parts[1], ".git"), nil
		}
		return "", "", fmt.Errorf("invalid GitHub repository %q (expected owner/repo)", s)
	}

	// SCP-like SSH remote: git@github.com:owner/repo.git
	if strings.HasPrefix(s, "git@") {
		colon := strings.IndexByte(s, ':')
		if colon < 0 {
			return "", "", fmt.Errorf("invalid SSH remote URL")
		}
		pathPart := strings.Trim(s[colon+1:], "/")
		parts := strings.Split(pathPart, "/")
		if len(parts) == 2 && parts[0] != "" && parts[1] != "" {
			return parts[0], strings.TrimSuffix(parts[1], ".git"), nil
		}
		return "", "", fmt.Errorf("cannot parse owner/repo from SSH remote path %q", pathPart)
	}

	u, parseErr := url.Parse(s)
	if parseErr != nil {
		return "", "", errors.New("invalid git remote URL")
	}
	// Scrub userinfo so credentials can never appear in errors.
	u.User = nil
	pathPart := strings.Trim(u.Path, "/")
	parts := strings.Split(pathPart, "/")
	if len(parts) != 2 || parts[0] == "" || parts[1] == "" {
		return "", "", fmt.Errorf("cannot parse owner/repo from remote URL %s", u.String())
	}
	return parts[0], strings.TrimSuffix(parts[1], ".git"), nil
}

// DetectGitHubRepo reads the git remote URL from repoRoot and extracts owner/repo.
func DetectGitHubRepo(ctx context.Context, repoRoot, remote string) (owner, repo string, err error) {
	if strings.TrimSpace(remote) == "" {
		remote = "origin"
	}
	gitBin, err := rt.LookupTool("git")
	if err != nil {
		return "", "", err
	}
	res, err := rt.RunCommand(ctx, repoRoot, nil, nil, gitBin, "remote", "get-url", remote)
	if err != nil {
		return "", "", fmt.Errorf("git remote get-url %s failed: %w", remote, err)
	}
	return ParseGitHubRepo(res.Output)
}

func (c *GitHubClient) httpClient() *http.Client {
	if c.HTTPClient != nil {
		return c.HTTPClient
	}
	return &http.Client{Timeout: 5 * time.Minute}
}

func (c *GitHubClient) apiBase() string {
	if strings.TrimSpace(c.APIBaseURL) != "" {
		return strings.TrimRight(c.APIBaseURL, "/")
	}
	return defaultGitHubAPIBase
}

func (c *GitHubClient) uploadBase() string {
	if strings.TrimSpace(c.UploadBaseURL) != "" {
		return strings.TrimRight(c.UploadBaseURL, "/")
	}
	return defaultGitHubUploadBase
}

func (c *GitHubClient) setHeaders(req *http.Request) {
	req.Header.Set("Accept", "application/vnd.github+json")
	req.Header.Set("X-GitHub-Api-Version", "2022-11-28")
	req.Header.Set("User-Agent", "dialtone-cli")
	if c.Token != "" {
		req.Header.Set("Authorization", "Bearer "+c.Token)
	}
}

// GetReleaseByTag fetches the GitHub release associated with tag.
func (c *GitHubClient) GetReleaseByTag(ctx context.Context, owner, repo, tag string) (*Release, error) {
	endpoint := fmt.Sprintf("%s/repos/%s/%s/releases/tags/%s", c.apiBase(), url.PathEscape(owner), url.PathEscape(repo), url.PathEscape(tag))
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, endpoint, nil)
	if err != nil {
		return nil, err
	}
	c.setHeaders(req)

	resp, err := c.httpClient().Do(req)
	if err != nil {
		return nil, fmt.Errorf("github GET release %s: %w", tag, err)
	}
	defer resp.Body.Close()

	body, err := io.ReadAll(io.LimitReader(resp.Body, 4<<20))
	if err != nil {
		return nil, fmt.Errorf("read github response: %w", err)
	}
	if resp.StatusCode == http.StatusNotFound {
		return nil, ErrReleaseNotFound
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return nil, formatGitHubError("GET release", resp.StatusCode, body)
	}

	var rel Release
	if err := json.Unmarshal(body, &rel); err != nil {
		return nil, fmt.Errorf("decode github release: %w", err)
	}
	return &rel, nil
}

// CreateRelease creates a new GitHub release for the given tag.
func (c *GitHubClient) CreateRelease(ctx context.Context, owner, repo string, payload CreateReleaseRequest) (*Release, error) {
	endpoint := fmt.Sprintf("%s/repos/%s/%s/releases", c.apiBase(), url.PathEscape(owner), url.PathEscape(repo))
	raw, err := json.Marshal(payload)
	if err != nil {
		return nil, err
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, endpoint, bytes.NewReader(raw))
	if err != nil {
		return nil, err
	}
	c.setHeaders(req)
	req.Header.Set("Content-Type", "application/json")

	resp, err := c.httpClient().Do(req)
	if err != nil {
		return nil, fmt.Errorf("github POST release %s: %w", payload.TagName, err)
	}
	defer resp.Body.Close()

	body, err := io.ReadAll(io.LimitReader(resp.Body, 4<<20))
	if err != nil {
		return nil, fmt.Errorf("read github response: %w", err)
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return nil, formatGitHubError("create release", resp.StatusCode, body)
	}

	var rel Release
	if err := json.Unmarshal(body, &rel); err != nil {
		return nil, fmt.Errorf("decode created github release: %w", err)
	}
	return &rel, nil
}

// EnsureRelease fetches an existing release for tag or creates one if absent.
func (c *GitHubClient) EnsureRelease(ctx context.Context, owner, repo string, req CreateReleaseRequest) (rel *Release, created bool, err error) {
	rel, err = c.GetReleaseByTag(ctx, owner, repo, req.TagName)
	if err == nil {
		return rel, false, nil
	}
	if !errors.Is(err, ErrReleaseNotFound) {
		return nil, false, err
	}
	rel, err = c.CreateRelease(ctx, owner, repo, req)
	if err != nil {
		return nil, false, err
	}
	return rel, true, nil
}

// DeleteReleaseAsset removes an existing release asset by ID so a replacement can be uploaded cleanly.
func (c *GitHubClient) DeleteReleaseAsset(ctx context.Context, owner, repo string, assetID int64) error {
	endpoint := fmt.Sprintf("%s/repos/%s/%s/releases/assets/%d", c.apiBase(), url.PathEscape(owner), url.PathEscape(repo), assetID)
	req, err := http.NewRequestWithContext(ctx, http.MethodDelete, endpoint, nil)
	if err != nil {
		return err
	}
	c.setHeaders(req)

	resp, err := c.httpClient().Do(req)
	if err != nil {
		return fmt.Errorf("github DELETE asset %d: %w", assetID, err)
	}
	defer resp.Body.Close()

	if resp.StatusCode == http.StatusNoContent || resp.StatusCode == http.StatusOK || resp.StatusCode == http.StatusNotFound {
		return nil
	}
	body, _ := io.ReadAll(io.LimitReader(resp.Body, 1<<20))
	return formatGitHubError("delete release asset", resp.StatusCode, body)
}

// UploadReleaseAsset uploads filePath to rel, replacing any existing asset of the same name.
func (c *GitHubClient) UploadReleaseAsset(ctx context.Context, owner, repo string, rel *Release, filePath string) (*ReleaseAsset, error) {
	assetName := filepath.Base(filePath)
	for _, existing := range rel.Assets {
		if existing.Name == assetName {
			if err := c.DeleteReleaseAsset(ctx, owner, repo, existing.ID); err != nil {
				return nil, fmt.Errorf("replace existing asset %s: %w", assetName, err)
			}
		}
	}

	uploadEndpoint, err := buildAssetUploadURL(rel.UploadURL, c.uploadBase(), owner, repo, rel.ID, assetName)
	if err != nil {
		return nil, err
	}

	f, err := os.Open(filePath)
	if err != nil {
		return nil, fmt.Errorf("open asset %s: %w", filePath, err)
	}
	defer f.Close()

	info, err := f.Stat()
	if err != nil {
		return nil, fmt.Errorf("stat asset %s: %w", filePath, err)
	}

	req, err := http.NewRequestWithContext(ctx, http.MethodPost, uploadEndpoint, f)
	if err != nil {
		return nil, err
	}
	c.setHeaders(req)
	req.ContentLength = info.Size()
	if strings.HasSuffix(assetName, ".sha256") || strings.HasSuffix(assetName, ".txt") {
		req.Header.Set("Content-Type", "text/plain; charset=utf-8")
	} else {
		req.Header.Set("Content-Type", "application/octet-stream")
	}

	resp, err := c.httpClient().Do(req)
	if err != nil {
		return nil, fmt.Errorf("upload asset %s: %w", assetName, err)
	}
	defer resp.Body.Close()

	body, err := io.ReadAll(io.LimitReader(resp.Body, 4<<20))
	if err != nil {
		return nil, fmt.Errorf("read upload response for %s: %w", assetName, err)
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return nil, formatGitHubError("upload asset "+assetName, resp.StatusCode, body)
	}

	var uploaded ReleaseAsset
	if err := json.Unmarshal(body, &uploaded); err != nil {
		return nil, fmt.Errorf("decode uploaded asset %s: %w", assetName, err)
	}
	return &uploaded, nil
}

func buildAssetUploadURL(relUploadURL, fallbackUploadBase, owner, repo string, releaseID int64, assetName string) (string, error) {
	base := strings.TrimSpace(relUploadURL)
	if idx := strings.IndexByte(base, '{'); idx >= 0 {
		base = base[:idx]
	}
	if base == "" {
		base = fmt.Sprintf("%s/repos/%s/%s/releases/%d/assets", strings.TrimRight(fallbackUploadBase, "/"), url.PathEscape(owner), url.PathEscape(repo), releaseID)
	}
	u, err := url.Parse(base)
	if err != nil {
		return "", fmt.Errorf("invalid release upload URL: %w", err)
	}
	q := u.Query()
	q.Set("name", assetName)
	u.RawQuery = q.Encode()
	return u.String(), nil
}

func formatGitHubError(action string, statusCode int, body []byte) error {
	var apiErr struct {
		Message string `json:"message"`
	}
	if err := json.Unmarshal(body, &apiErr); err == nil && strings.TrimSpace(apiErr.Message) != "" {
		return fmt.Errorf("github %s failed (HTTP %d): %s", action, statusCode, strings.TrimSpace(apiErr.Message))
	}
	msg := strings.TrimSpace(string(body))
	if len(msg) > 256 {
		msg = msg[:256] + "..."
	}
	return fmt.Errorf("github %s failed (HTTP %d): %s", action, statusCode, msg)
}
