package main

import (
	"context"
	"encoding/json"
	"fmt"
	"net"
	"net/http"
	"net/netip"
	"sync/atomic"

	"github.com/containers/gvisor-tap-vsock/pkg/types"
	"github.com/containers/gvisor-tap-vsock/pkg/virtualnetwork"
)

// The host supplies a fresh challenge to the two peers at launch. Only the
// host-side control socket accepts confirmation after Guest.Init.
type linkLaunch struct {
	Plan      ipv6LinkPlan `json:"plan"`
	Challenge string       `json:"challenge"`
}

type guestLink struct {
	dns           *cloudDNSResolver
	launch        *linkLaunch
	guard         platformGuard
	nativeUDP     *nativeUDPForwarder
	confirmed     atomic.Bool
	enabled       atomic.Bool
	initialNative bool
}

func (l *guestLink) ready() bool {
	return l != nil && l.enabled.Load() && l.confirmed.Load()
}

func (l *guestLink) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	if l.guard.cloud && boundedScan(r.Context(), controlScans, func(ctx context.Context) error {
		return l.guard.checkLiveScope(ctx, netip.AddrPort{})
	}) != nil {
		http.Error(w, "managed link outside Runner network", http.StatusServiceUnavailable)
		return
	}
	switch r.Method {
	case http.MethodPost:
		// Local opt-in enables IPv6 even without an explicit native rule.
		needsRoute := l.enabled.Load() && (!l.guard.cloud || l.initialNative)
		var proof linkLaunch
		if l.launch == nil || json.NewDecoder(http.MaxBytesReader(w, r.Body, 1024)).Decode(&proof) != nil ||
			proof != *l.launch || (needsRoute && l.guard.checkIPv6(r.Context(), controlScans) != nil) ||
			!l.confirmed.CompareAndSwap(false, true) {
			http.Error(w, "invalid guest link confirmation", http.StatusConflict)
			return
		}
		w.WriteHeader(http.StatusNoContent)
	case http.MethodGet:
		w.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(w).Encode(struct {
			Scope     *cloudScope `json:"scope"`
			Launch    *linkLaunch `json:"launch"`
			Confirmed bool        `json:"confirmed"`
		}{l.guard.scope, l.launch, l.confirmed.Load()})
	default:
		w.WriteHeader(http.StatusMethodNotAllowed)
	}
}

func openNetwork(ctx context.Context, cfg GvproxyConfig, tap *types.Configuration, transport egressTransport) (*virtualnetwork.VirtualNetwork, egressTransport, error) {
	if err := cfg.preparePlatformScope(); err != nil {
		return nil, transport, err
	}
	link := &guestLink{launch: cfg.IPv6, guard: cfg.guard}
	transport.link = link
	tap.Enabled = link.enabled.Load
	if cfg.IPv6 != nil && cfg.CloudScope != nil {
		var selected cloudIPv6Uplink
		err := boundedScan(ctx, controlScans, func(ctx context.Context) error {
			uplink, err := cfg.CloudScope.ipv6Uplink(ctx)
			if err != nil {
				return err
			}
			selected = uplink
			return uplink.checkRoute(ctx, cloudIPv6Probe)
		})
		// A lost route must not prevent an IPv4-only start. configure rejects
		// a policy requiring native IPv6 when the launch is absent.
		if err != nil {
			link.launch = nil
		} else {
			link.guard.uplink = selected
		}
	}
	if link.launch != nil {
		link.nativeUDP = &nativeUDPForwarder{ctx: ctx}
		if link.guard.cloud {
			tap.CheckNative = func(ctx context.Context) bool {
				return link.guard.checkIPv6(ctx, switchScans) == nil
			}
		}
		plan := cfg.IPv6.Plan
		gateway, err := plan.prefix()
		if err != nil || len(cfg.IPv6.Challenge) != 32 {
			return nil, transport, fmt.Errorf("invalid guest IPv6 launch")
		}
		mac, err := net.ParseMAC(cfg.GuestMac)
		if err != nil {
			return nil, transport, err
		}
		tap.IPv6Link = &types.IPv6Link{Gateway: gateway, Guest: plan.Guest, GuestMAC: mac, AllowTraffic: link.enabled.Load, AllowData: link.ready}
	}

	if cfg.CloudScope != nil {
		link.dns = &cloudDNSResolver{endpoint: netip.MustParseAddrPort("169.254.169.254:53")}
	}
	if link.launch != nil && link.dns != nil {
		vn, err := virtualnetwork.NewWithDNSResolver(ctx, tap, link.dns)
		return vn, transport, err
	}
	vn, err := virtualnetwork.New(tap)
	return vn, transport, err
}

func nativeRules(filter *AllowNetFilter) bool {
	if filter == nil || filter.policy == nil {
		return false
	}
	for _, rules := range []ruleSet{filter.policy.allow, filter.policy.deny} {
		for _, rule := range rules {
			if rule.prefix.Addr().Is6() {
				return true
			}
		}
	}
	return false
}

func (l *guestLink) configure(ctx context.Context, d *egressDialer, previous *outboundSnapshot, disabled bool) error {
	native := !disabled && nativeRules(d.filter)
	// Closing the NIC must remain possible after the host loses its IPv6 route.
	if !disabled && (native || (previous != nil && previous.policy.Mode == "enabled" && nativeRules(previous.filter))) {
		if l == nil || l.launch == nil || (previous != nil && !l.confirmed.Load()) {
			return errNativeUnavailable
		}
		if err := l.guard.checkIPv6(ctx, controlScans); err != nil {
			return err
		}
	}
	if l != nil {
		if previous == nil {
			l.initialNative = native
		}
		d.guard, d.nativeUDP, d.enabled = l.guard, l.nativeUDP, l.enabled.Load
		if l.launch != nil {
			d.nativeReady = l.ready
			d.nativeSubnet = netip.PrefixFrom(l.launch.Plan.Guest, 64).Masked()
		}
	}
	return nil
}
