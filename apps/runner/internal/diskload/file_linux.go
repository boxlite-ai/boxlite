// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

//go:build linux

package diskload

import (
	"errors"
	"syscall"
)

// openDirectFile opens path for direct IO, so each write reaches the device
// before returning instead of landing in the page cache. The block and the
// offsets are page-aligned, which ext4 requires. Filesystems without direct
// IO (tmpfs, some overlays) fall back to synchronous writes. extra carries
// the creation flags.
func openDirectFile(path string, extra int) (int, error) {
	flags := syscall.O_WRONLY | syscall.O_CLOEXEC | extra
	fd, err := syscall.Open(path, flags|syscall.O_DIRECT, 0o600)
	if errors.Is(err, syscall.EINVAL) {
		fd, err = syscall.Open(path, flags|syscall.O_SYNC, 0o600)
	}
	return fd, err
}

// preallocate reserves size bytes and sets the file size. ext4 only lets
// direct writes run in parallel when they overwrite blocks inside i_size; a
// write past it takes the exclusive inode lock until the I/O completes.
func preallocate(fd int, size int64) error {
	return syscall.Fallocate(fd, 0, 0, size)
}
