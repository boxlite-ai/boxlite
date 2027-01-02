//go:build !linux

// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package services

import (
	"context"
	"errors"
	"net"

	sdkboxlite "github.com/boxlite-ai/boxlite/sdks/go"
)

var errVsockUnavailable = errors.New("VSOCK is unavailable")

func memoryGrowthPeer(context.Context, net.Conn, MemoryGrowthRuntime) (sdkboxlite.BoxInfo, error) {
	return sdkboxlite.BoxInfo{}, errVsockUnavailable
}

func listenMemoryGrowthEndpoint() (net.Listener, error) {
	return nil, errVsockUnavailable
}
