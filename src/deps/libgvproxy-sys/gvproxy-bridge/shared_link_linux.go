package main

import (
	"net"

	"golang.org/x/sys/unix"
)

// Poll without consuming data or retaining a descriptor across a concurrent Close.
func sharedHangup(conn net.Conn) bool {
	stream, ok := conn.(*net.UnixConn)
	if !ok {
		return false
	}
	raw, err := stream.SyscallConn()
	if err != nil {
		return true
	}
	var disconnected bool
	err = raw.Control(func(fd uintptr) {
		fds := []unix.PollFd{{Fd: int32(fd), Events: unix.POLLRDHUP}}
		_, err := unix.Poll(fds, 0)
		disconnected = (err != nil && err != unix.EINTR) ||
			fds[0].Revents&(unix.POLLRDHUP|unix.POLLERR|unix.POLLHUP|unix.POLLNVAL) != 0
	})
	return err != nil || disconnected
}
