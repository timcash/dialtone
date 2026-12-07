//go:build !windows

package pathdoctor

import (
	"errors"
	"os"
	"path/filepath"
	"runtime"
	"time"
)

type osStore struct{}

// NewOSStore returns a Store backed by the live non-Windows environment.
func NewOSStore() Store {
	return &osStore{}
}

func (*osStore) OS() string {
	return runtime.GOOS
}

func (*osStore) HomeDir() (string, error) {
	return os.UserHomeDir()
}

func (*osStore) DirExists(path string) bool {
	info, err := os.Stat(path)
	return err == nil && info.IsDir()
}

func (*osStore) ProcessPath() string {
	return os.Getenv("PATH")
}

func (*osStore) ReadUserPath() (string, bool, error) {
	return "", false, nil
}

func (*osStore) WriteUserPath(_ string) error {
	return errors.New("modifying User PATH is only supported on Windows")
}

func (*osStore) BroadcastSettingChange() error {
	return nil
}

func (s *osStore) BackupDir() (string, error) {
	home, err := s.HomeDir()
	if err != nil {
		return "", err
	}
	return filepath.Join(home, ".dialtone", "backups"), nil
}

func (*osStore) Now() time.Time {
	return time.Now()
}
