//go:build !linux

// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package services

import (
	"errors"
	"net"
)

var errVsockUnavailable = errors.New("VSOCK is unavailable")

func listenMemoryGrowthEndpoint() (net.Listener, error) {
	return nil, errVsockUnavailable
}
