// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

//go:build !linux

package diskload

import "syscall"

// openBurstFile uses synchronous writes off Linux. macOS has no O_DIRECT;
// O_SYNC still makes each write reach the device before it returns.
func openBurstFile(path string) (int, error) {
	return syscall.Open(path, syscall.O_WRONLY|syscall.O_CREAT|syscall.O_EXCL|syscall.O_CLOEXEC|syscall.O_SYNC, 0o600)
}

// preallocate sets the file size so the writers stay inside it, as on Linux.
func preallocate(fd int, size int64) error {
	return syscall.Ftruncate(fd, size)
}
