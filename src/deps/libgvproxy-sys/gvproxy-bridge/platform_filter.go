package main

import (
	"context"
	"errors"
	"fmt"
	"net"
	"net/netip"
	"syscall"
)

// Scope identifies the Runner uplink. Destination policy belongs to the Box.
type platformGuard struct {
	cloud      bool
	scope      *cloudScope
	uplink     cloudIPv6Uplink
	localProbe func(context.Context) error
}

func (guard platformGuard) denies(address netip.Addr) bool {
	address = address.Unmap()
	return guard.cloud && address.Is6() && (guard.uplink.device == "" || !globalEgressIPv6(address))
}

var errNativeUnavailable = errors.New("native IPv6 requires a confirmed link and route")

func probeLocalRoute(ctx context.Context) error {
	conn, err := (&net.Dialer{}).DialContext(ctx, "udp6", cloudIPv6Probe.String())
	if err != nil {
		return err
	}
	defer conn.Close()
	source := conn.LocalAddr().(*net.UDPAddr).AddrPort().Addr()
	if !source.Is6() || !source.IsGlobalUnicast() {
		return errNativeUnavailable
	}
	return nil
}

func (guard platformGuard) checkIPv6(ctx context.Context, slots chan struct{}) error {
	err := boundedScan(ctx, slots, func(ctx context.Context) error {
		if !guard.cloud {
			if guard.localProbe != nil {
				return guard.localProbe(ctx)
			}
			return probeLocalRoute(ctx)
		}
		if guard.uplink.device == "" || guard.scope == nil {
			return errNativeUnavailable
		}
		uplink, err := guard.scope.ipv6Uplink(ctx)
		if err != nil {
			return err
		}
		if uplink != guard.uplink {
			return fmt.Errorf("managed IPv6 uplink changed")
		}
		return uplink.checkRoute(ctx, cloudIPv6Probe)
	})
	if ctx.Err() != nil {
		return ctx.Err()
	}
	if errors.Is(err, syscall.ENETUNREACH) {
		return errNativeUnavailable
	}
	return err
}
