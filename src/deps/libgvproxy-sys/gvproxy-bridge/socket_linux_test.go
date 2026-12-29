package main

import (
	"errors"
	"net"
	"os"
	"os/exec"
	"syscall"
	"testing"
)

// A bind can take the last descriptor, leaving none to pin the inode.
// Keep the descriptor limit local to a disposable test process.
func TestGvproxyShutdownAfterPinFailure(t *testing.T) {
	if os.Getenv("BOXLITE_TEST_PIN_FAILURE") == "" {
		cmd := exec.Command(os.Args[0], "-test.run=^TestGvproxyShutdownAfterPinFailure$")
		cmd.Env = append(os.Environ(), "BOXLITE_TEST_PIN_FAILURE=1")
		if output, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("descriptor pressure: %v\n%s", err, output)
		}
		return
	}

	cfg := managedSocketConfig(t)
	// Initialize the poller before measuring available descriptors.
	ln, err := net.Listen("unix", cfg.SocketPath)
	if err != nil {
		t.Fatal(err)
	}
	ln.Close()
	var original syscall.Rlimit
	if err := syscall.Getrlimit(syscall.RLIMIT_NOFILE, &original); err != nil {
		t.Fatal(err)
	}
	for _, slots := range []int{1, 3} { // guest, then control
		var reserved []*os.File
		for range slots {
			file, err := os.Open(os.DevNull)
			if err != nil {
				t.Fatal(err)
			}
			reserved = append(reserved, file)
		}
		limit := original
		limit.Cur = uint64(reserved[slots-1].Fd()) + 1
		for _, file := range reserved {
			file.Close()
		}
		if err := syscall.Setrlimit(syscall.RLIMIT_NOFILE, &limit); err != nil {
			t.Fatal(err)
		}
		_, bindErr := startGvproxy(cfg, nil)
		if err := syscall.Setrlimit(syscall.RLIMIT_NOFILE, &original); err != nil {
			t.Fatal(err)
		}
		if !errors.Is(bindErr, syscall.EMFILE) {
			t.Fatalf("with %d slots: expected EMFILE, got %v", slots, bindErr)
		}
		id, err := startGvproxy(cfg, nil)
		if err != nil {
			t.Fatalf("retry after %d free descriptors: %v", slots, err)
		}
		if !destroyGvproxy(id) {
			t.Fatal("retry did not release its sockets")
		}
	}
}
