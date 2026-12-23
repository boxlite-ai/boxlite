package main

import (
	"context"
	"fmt"
	"net/netip"
)

// The platform guard is fixed by host startup and shared across policy updates.
type platformGuard struct {
	protected []netip.Prefix
	cloud     bool
	scope     *cloudScope
	uplink    cloudIPv6Uplink
	guest     netip.Prefix
}

func compilePlatformGuard(cloud bool, subnet string) (platformGuard, error) {
	guard := platformGuard{cloud: cloud}
	if cloud {
		guest, err := netip.ParsePrefix(subnet)
		if err != nil || !guest.Addr().Is4() {
			return platformGuard{}, fmt.Errorf("Cloud platform guard requires an IPv4 guest subnet")
		}
		guard.guest = guest.Masked()
	}
	return guard, nil
}

func (guard platformGuard) denies(address netip.Addr) bool {
	address = address.Unmap()
	for _, prefix := range guard.protected {
		if prefix.Contains(address) {
			return true
		}
	}
	if !guard.cloud {
		return false
	}
	if address.Is6() {
		return guard.uplink.device == "" || !globalEgressIPv6(address)
	}
	if !address.Is4() || guard.guest.Contains(address) {
		return true
	}
	_, restricted := unroutableEgress(address.AsSlice())
	return restricted
}

func (guard platformGuard) supportsIPv6(ctx context.Context, slots chan struct{}) bool {
	if !guard.cloud {
		return true
	}
	if guard.uplink.device == "" || guard.scope == nil {
		return false
	}
	return boundedScan(ctx, slots, func(ctx context.Context) error {
		uplink, err := guard.scope.ipv6Uplink(ctx)
		if err != nil || uplink != guard.uplink {
			return fmt.Errorf("managed IPv6 uplink unavailable")
		}
		return uplink.checkRoute(ctx, cloudIPv6Probe)
	}) == nil
}
