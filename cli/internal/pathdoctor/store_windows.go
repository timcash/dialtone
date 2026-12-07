//go:build windows

package pathdoctor

import (
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"syscall"
	"time"
	"unsafe"
)

const (
	winEnvSubkey    = "Environment"
	winPathValue    = "Path"
	hwndBroadcast   = uintptr(0xFFFF)
	wmSettingChange = uintptr(0x001A)
	smtoAbortIfHung = uintptr(0x0002)
)

var (
	modAdvapi32            = syscall.NewLazyDLL("advapi32.dll")
	procRegCreateKeyExW    = modAdvapi32.NewProc("RegCreateKeyExW")
	procRegSetValueExW     = modAdvapi32.NewProc("RegSetValueExW")
	modUser32              = syscall.NewLazyDLL("user32.dll")
	procSendMessageTimeout = modUser32.NewProc("SendMessageTimeoutW")
)

type osStore struct{}

// NewOSStore returns a Store backed by the live Windows environment and HKCU registry.
func NewOSStore() Store {
	return &osStore{}
}

func (*osStore) OS() string {
	return "windows"
}

func (*osStore) HomeDir() (string, error) {
	if v := strings.TrimSpace(os.Getenv("USERPROFILE")); v != "" {
		return v, nil
	}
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
	subkeyPtr, err := syscall.UTF16PtrFromString(winEnvSubkey)
	if err != nil {
		return "", false, err
	}
	var hkey syscall.Handle
	err = syscall.RegOpenKeyEx(syscall.HKEY_CURRENT_USER, subkeyPtr, 0, syscall.KEY_QUERY_VALUE, &hkey)
	if err != nil {
		if errors.Is(err, syscall.ERROR_FILE_NOT_FOUND) {
			return "", false, nil
		}
		return "", false, err
	}
	defer syscall.RegCloseKey(hkey)

	valPtr, err := syscall.UTF16PtrFromString(winPathValue)
	if err != nil {
		return "", false, err
	}
	var valType uint32
	var size uint32
	err = syscall.RegQueryValueEx(hkey, valPtr, nil, &valType, nil, &size)
	if err != nil {
		if errors.Is(err, syscall.ERROR_FILE_NOT_FOUND) {
			return "", false, nil
		}
		return "", false, err
	}
	if size == 0 {
		return "", true, nil
	}
	buf := make([]uint16, (size+1)/2)
	err = syscall.RegQueryValueEx(hkey, valPtr, nil, &valType, (*byte)(unsafe.Pointer(&buf[0])), &size)
	if err != nil {
		return "", false, err
	}
	return syscall.UTF16ToString(buf), true, nil
}

func (*osStore) WriteUserPath(value string) error {
	subkeyPtr, err := syscall.UTF16PtrFromString(winEnvSubkey)
	if err != nil {
		return err
	}
	var hkey syscall.Handle
	var disposition uint32
	r1, _, _ := procRegCreateKeyExW.Call(
		uintptr(syscall.HKEY_CURRENT_USER),
		uintptr(unsafe.Pointer(subkeyPtr)),
		0,
		0,
		0,
		uintptr(syscall.KEY_SET_VALUE),
		0,
		uintptr(unsafe.Pointer(&hkey)),
		uintptr(unsafe.Pointer(&disposition)),
	)
	if r1 != 0 {
		return fmt.Errorf("RegCreateKeyExW HKCU\\%s failed: %w", winEnvSubkey, syscall.Errno(r1))
	}
	defer syscall.RegCloseKey(hkey)

	valPtr, err := syscall.UTF16PtrFromString(winPathValue)
	if err != nil {
		return err
	}
	data, err := syscall.UTF16FromString(value)
	if err != nil {
		return err
	}
	byteLen := uint32(len(data) * 2)
	r1, _, _ = procRegSetValueExW.Call(
		uintptr(hkey),
		uintptr(unsafe.Pointer(valPtr)),
		0,
		uintptr(syscall.REG_EXPAND_SZ),
		uintptr(unsafe.Pointer(&data[0])),
		uintptr(byteLen),
	)
	if r1 != 0 {
		return fmt.Errorf("RegSetValueExW HKCU\\%s\\%s failed: %w", winEnvSubkey, winPathValue, syscall.Errno(r1))
	}
	return nil
}

func (*osStore) BroadcastSettingChange() error {
	envPtr, err := syscall.UTF16PtrFromString(winEnvSubkey)
	if err != nil {
		return err
	}
	var result uintptr
	r1, _, callErr := procSendMessageTimeout.Call(
		hwndBroadcast,
		wmSettingChange,
		0,
		uintptr(unsafe.Pointer(envPtr)),
		smtoAbortIfHung,
		5000,
		uintptr(unsafe.Pointer(&result)),
	)
	if r1 == 0 {
		if callErr != nil && callErr != syscall.Errno(0) {
			return fmt.Errorf("SendMessageTimeoutW failed: %w", callErr)
		}
		return errors.New("SendMessageTimeoutW returned 0")
	}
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
