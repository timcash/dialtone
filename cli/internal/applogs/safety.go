package applogs

import (
	"fmt"
	"path/filepath"
	"strings"
)

// AllowedExtensions defines the only file extensions dialtone logs will ever read.
var AllowedExtensions = map[string]bool{
	".log":   true,
	".txt":   true,
	".jsonl": true,
	".out":   true,
	".err":   true,
}

var blockedDirNames = map[string]bool{
	"leveldb":            true,
	"cache":              true,
	"code cache":         true,
	"gpucache":           true,
	"dawngraphitecache":  true,
	"dawnwebgpucache":    true,
	"v8-code-cache":      true,
	"shadercache":        true,
	"grshadercache":      true,
	"gpupersistentcache": true,
	"partitions":         true,
	"local storage":      true,
	"session storage":    true,
	"keychains":          true,
	"sentry":             true,
}

var blockedFileSubstrings = []string{
	"auth",
	"token",
	"key",
	"credential",
	"cookie",
	"pairing",
	"pem",
	"crt",
	"sqlite",
	"local state",
	"local_state",
	"localstate",
}

// HasAllowedExtension reports whether the filename ends with one of the allowed log extensions.
func HasAllowedExtension(name string) bool {
	ext := strings.ToLower(filepath.Ext(name))
	return AllowedExtensions[ext]
}

// IsBlockedDirName reports whether a single directory name is on the never-read folder list.
// Note: Windows UWP "LocalCache" is explicitly permitted.
func IsBlockedDirName(name string) bool {
	lower := strings.ToLower(strings.TrimSpace(name))
	if lower == "" || lower == "localcache" {
		return false
	}
	return blockedDirNames[lower]
}

// IsBlockedFileName reports whether a file base name matches any never-read sensitive pattern.
func IsBlockedFileName(name string) bool {
	lower := strings.ToLower(strings.TrimSpace(name))
	if lower == "" {
		return true
	}
	for _, sub := range blockedFileSubstrings {
		if strings.Contains(lower, sub) {
			return true
		}
	}
	return false
}

// IsPathSafe checks that every directory component and the file name pass all never-read
// rules and that the file has an allowed log extension.
func IsPathSafe(path string) bool {
	cleaned := strings.TrimSpace(path)
	if cleaned == "" {
		return false
	}
	// Normalize both Windows and Unix separators so tests work identically on any host OS.
	normalized := strings.ReplaceAll(cleaned, "\\", "/")
	parts := strings.Split(normalized, "/")
	if len(parts) == 0 {
		return false
	}
	base := parts[len(parts)-1]
	if base == "" || base == "." || base == ".." {
		return false
	}
	if !HasAllowedExtension(base) {
		return false
	}
	if IsBlockedFileName(base) {
		return false
	}
	for _, dir := range parts[:len(parts)-1] {
		if IsBlockedDirName(dir) {
			return false
		}
	}
	return true
}

// ValidateFileFlag validates the user-supplied --file value.
// It rejects path separators, parent-directory traversal, unsafe shell characters,
// and names on the never-read list.
func ValidateFileFlag(raw string) error {
	name := strings.TrimSpace(raw)
	if name == "" {
		return fmt.Errorf("--file must not be empty")
	}
	if strings.ContainsAny(name, `/\`) || strings.Contains(name, "..") || strings.ContainsRune(name, '\x00') {
		return fmt.Errorf("--file %q must be a base name without path separators or traversal", raw)
	}
	if strings.ContainsAny(name, ";|&$`<>\"'\r\n") {
		return fmt.Errorf("--file %q contains disallowed characters", raw)
	}
	if IsBlockedFileName(name) {
		return fmt.Errorf("--file %q is refused because it matches the never-read list", raw)
	}
	return nil
}
