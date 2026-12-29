//go:build !linux

package main

import "net"

func sharedHangup(net.Conn) bool { return false }

func main() {}
