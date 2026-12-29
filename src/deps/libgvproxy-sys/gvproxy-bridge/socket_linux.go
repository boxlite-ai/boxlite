package main

import (
	"os"

	"golang.org/x/sys/unix"
)

// A QEMU listener closes after the first accept. Keep a reference to its
// filesystem inode until unlink, even after the guest stream has gone away.
// Otherwise a replacement listener can reuse the original device and inode.
func pinSocket(path string) (*os.File, error) {
	return os.OpenFile(path, unix.O_PATH|unix.O_NOFOLLOW, 0)
}
