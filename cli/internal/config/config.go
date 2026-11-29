package config

import (
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
)

const (
	ManifestFileName = "dialtone.json"
	ProtocolVersion  = 1
)

// Manifest models the root dialtone.json file defined by the template3 layout.
type Manifest struct {
	Name            string `json:"name"`
	CLIName         string `json:"cli_name,omitempty"`
	RuntimeLanguage string `json:"runtime_language"`
	RuntimePath     string `json:"runtime_path"`
	RuntimeBinary   string `json:"runtime_binary,omitempty"`
	CLIVersion      string `json:"cli_version"`
	RuntimeVersion  string `json:"runtime_version"`
	ProtocolVersion int    `json:"protocol_version"`
	HasSite         bool   `json:"has_site"`
	SitePath        string `json:"site_path,omitempty"`
	DistDir         string `json:"dist_dir,omitempty"`
	LogsDir         string `json:"logs_dir,omitempty"`
}

// Config pairs the parsed manifest with resolved absolute workspace paths.
type Config struct {
	RepoRoot     string
	ManifestPath string
	Manifest     Manifest
}

// FindRepoRoot walks upward from startDir looking for dialtone.json.
func FindRepoRoot(startDir string) (string, error) {
	if startDir == "" {
		wd, err := os.Getwd()
		if err != nil {
			return "", fmt.Errorf("resolve working directory: %w", err)
		}
		startDir = wd
	}
	dir, err := filepath.Abs(startDir)
	if err != nil {
		return "", fmt.Errorf("resolve absolute path: %w", err)
	}
	for {
		candidate := filepath.Join(dir, ManifestFileName)
		if info, err := os.Stat(candidate); err == nil && !info.IsDir() {
			return dir, nil
		}
		parent := filepath.Dir(dir)
		if parent == dir {
			return "", fmt.Errorf("could not locate %s from %s", ManifestFileName, startDir)
		}
		dir = parent
	}
}

// Load discovers and validates dialtone.json starting from startDir.
func Load(startDir string) (*Config, error) {
	root, err := FindRepoRoot(startDir)
	if err != nil {
		return nil, err
	}
	return LoadFromRoot(root)
}

// LoadFromRoot reads and validates dialtone.json at an explicit repository root.
func LoadFromRoot(root string) (*Config, error) {
	absRoot, err := filepath.Abs(root)
	if err != nil {
		return nil, fmt.Errorf("resolve repo root: %w", err)
	}
	manifestPath := filepath.Join(absRoot, ManifestFileName)
	data, err := os.ReadFile(manifestPath)
	if err != nil {
		return nil, fmt.Errorf("read %s: %w", manifestPath, err)
	}
	var m Manifest
	if err := json.Unmarshal(data, &m); err != nil {
		return nil, fmt.Errorf("parse %s: %w", manifestPath, err)
	}
	if err := m.Validate(); err != nil {
		return nil, fmt.Errorf("invalid %s: %w", manifestPath, err)
	}
	if m.CLIName == "" {
		m.CLIName = m.Name
	}
	if m.RuntimeBinary == "" {
		m.RuntimeBinary = m.Name
	}
	if m.DistDir == "" {
		m.DistDir = "dist"
	}
	if m.LogsDir == "" {
		m.LogsDir = "logs"
	}
	return &Config{
		RepoRoot:     absRoot,
		ManifestPath: manifestPath,
		Manifest:     m,
	}, nil
}

// Validate checks required template3 manifest fields.
func (m Manifest) Validate() error {
	if m.Name == "" {
		return errors.New("name is required")
	}
	if m.RuntimeLanguage == "" {
		return errors.New("runtime_language is required")
	}
	if m.RuntimePath == "" {
		return errors.New("runtime_path is required")
	}
	if m.CLIVersion == "" {
		return errors.New("cli_version is required")
	}
	if m.RuntimeVersion == "" {
		return errors.New("runtime_version is required")
	}
	if m.ProtocolVersion != ProtocolVersion {
		return fmt.Errorf("protocol_version must be %d, got %d", ProtocolVersion, m.ProtocolVersion)
	}
	return nil
}

// RuntimeDir returns the absolute path to the runtime root.
func (c *Config) RuntimeDir() string {
	return filepath.Join(c.RepoRoot, filepath.FromSlash(c.Manifest.RuntimePath))
}

// DistDir returns the absolute path to dist/.
func (c *Config) DistDir() string {
	return filepath.Join(c.RepoRoot, filepath.FromSlash(c.Manifest.DistDir))
}

// LogsDir returns the absolute path to logs/.
func (c *Config) LogsDir() string {
	return filepath.Join(c.RepoRoot, filepath.FromSlash(c.Manifest.LogsDir))
}

// CLIDir returns the absolute path to cli/.
func (c *Config) CLIDir() string {
	return filepath.Join(c.RepoRoot, "cli")
}

// SiteDir returns the absolute path to the web HUD directory if configured.
func (c *Config) SiteDir() string {
	if !c.Manifest.HasSite || c.Manifest.SitePath == "" {
		return ""
	}
	return filepath.Join(c.RepoRoot, filepath.FromSlash(c.Manifest.SitePath))
}
