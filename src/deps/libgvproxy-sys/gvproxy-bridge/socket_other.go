//go:build !linux

package main

import "os"

// The macOS datagram socket stays bound for the network lifetime.
func pinSocket(string) (*os.File, error) { return nil, nil }
