package blob

import (
	"context"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

// fakeHost puts stand-ins for the tools this package shells out to on
// PATH, and returns a func listing which ones have run so far.
func fakeHost(t *testing.T, mounted bool, totalBytes, freeBytes int64) func() string {
	t.Helper()
	bin := t.TempDir()
	calls := filepath.Join(bin, "calls")

	findmntExit := 1
	if mounted {
		findmntExit = 0
	}
	scripts := map[string]string{
		"findmnt":  fmt.Sprintf("exit %d", findmntExit),
		"df":       fmt.Sprintf("echo 'size avail'; echo '%d %d'", totalBytes, freeBytes),
		"du":       "echo '0 x'",
		"truncate": "",
		"losetup":  "echo /dev/loop0",
		"btrfs":    "",
		// Fails so an unmounted blob stops at bootstrap, before
		// anything would touch a real mount.
		"mkfs.btrfs": "exit 1",
	}
	for name, body := range scripts {
		script := fmt.Sprintf("#!/bin/sh\necho %s >> '%s'\n%s\n", name, calls, body)
		if err := os.WriteFile(filepath.Join(bin, name), []byte(script), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	t.Setenv("PATH", bin)

	return func() string {
		out, err := os.ReadFile(calls)
		if err != nil && !os.IsNotExist(err) {
			t.Fatal(err)
		}
		return strings.Join(strings.Fields(string(out)), " ")
	}
}

func testManager(t *testing.T, ready bool) *Manager {
	t.Helper()
	dir := t.TempDir()
	mount := filepath.Join(dir, "mnt")
	if err := os.MkdirAll(filepath.Join(mount, "content", "workshop"), 0o755); err != nil {
		t.Fatal(err)
	}
	m := NewManager(filepath.Join(dir, "content.img"), mount, 0)
	m.ready.Store(ready)
	return m
}

// Holding mu stands in for a shrink or another reconcile in progress: a
// publish with room to spare must neither wait for it nor walk the tree.
func TestPublishWithRoomSkipsLockAndTreeWalk(t *testing.T) {
	calls := fakeHost(t, true, 20<<30, publishMinFreeBytes)
	m := testManager(t, true)
	m.mu.Lock()
	defer m.mu.Unlock()

	done := make(chan error, 1)
	go func() { done <- m.EnsurePublishable(context.Background()) }()
	select {
	case err := <-done:
		if err != nil {
			t.Fatal(err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("EnsurePublishable blocked on mu")
	}
	if got, want := calls(), "findmnt df"; got != want {
		t.Errorf("ran %q, want %q", got, want)
	}
}

// The regression that matters most: a filling blob must still grow.
func TestPublishLowOnSpaceStillGrows(t *testing.T) {
	calls := fakeHost(t, true, 20<<30, publishMinFreeBytes-1)
	m := testManager(t, true)

	if err := m.EnsurePublishable(context.Background()); err != nil {
		t.Fatal(err)
	}
	for _, tool := range []string{"du", "truncate", "btrfs"} {
		if !strings.Contains(calls(), tool) {
			t.Errorf("ran %q, want a grow including %s", calls(), tool)
		}
	}
}

// Mounted but not known to have finished bootstrapping, e.g. the first
// publish after this process restarts.
func TestFirstPublishFullyReconciles(t *testing.T) {
	calls := fakeHost(t, true, 20<<30, headroomBytes)
	m := testManager(t, false)

	if err := m.EnsurePublishable(context.Background()); err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(calls(), "du") {
		t.Errorf("ran %q, want a full reconcile", calls())
	}
	if !m.ready.Load() {
		t.Error("a successful reconcile should mark the blob ready")
	}
}

// The mount can disappear under a running process. df would then report
// the host filesystem, so ample "free" space must not be believed.
func TestPublishRemountsIfBlobIsGone(t *testing.T) {
	calls := fakeHost(t, false, 900<<30, 800<<30)
	m := testManager(t, true)

	if err := m.EnsurePublishable(context.Background()); err == nil {
		t.Fatal("want the stubbed bootstrap failure, got nil")
	}
	if !strings.Contains(calls(), "mkfs.btrfs") {
		t.Errorf("ran %q, want a bootstrap attempt", calls())
	}
}
