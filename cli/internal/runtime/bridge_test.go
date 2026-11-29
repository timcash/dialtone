package runtime

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestCopyFileWithSHA256(t *testing.T) {
	dir := t.TempDir()
	src := filepath.Join(dir, "src.bin")
	dst := filepath.Join(dir, "dist", "dialtone-test")
	if err := os.WriteFile(src, []byte("hello dialtone\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	digest, size, err := CopyFileWithSHA256(src, dst)
	if err != nil {
		t.Fatalf("CopyFileWithSHA256: %v", err)
	}
	if size != int64(len("hello dialtone\n")) {
		t.Fatalf("unexpected size: %d", size)
	}
	shaRaw, err := os.ReadFile(dst + ".sha256")
	if err != nil {
		t.Fatalf("read .sha256: %v", err)
	}
	want := digest + "  dialtone-test\n"
	if string(shaRaw) != want {
		t.Fatalf("got %q, want %q", string(shaRaw), want)
	}
}

func TestPickLoopbackAddr(t *testing.T) {
	addr, err := PickLoopbackAddr("")
	if err != nil {
		t.Fatalf("PickLoopbackAddr empty: %v", err)
	}
	if !strings.HasPrefix(addr, "127.0.0.1:") {
		t.Fatalf("expected loopback addr, got %q", addr)
	}
	if _, err := PickLoopbackAddr("0.0.0.0:8788"); err == nil {
		t.Fatal("expected rejection of non-loopback address")
	}
}
