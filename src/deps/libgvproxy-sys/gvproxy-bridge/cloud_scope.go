package main

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"net"
	"net/netip"
	"strings"
	"time"
)

// Cloud scope comes from the Runner's deployment, independently of Box policy.
type cloudScope struct {
	Version    int    `json:"version"`
	Stage      string `json:"stage"`
	Box        string `json:"box"`
	Runner     string `json:"runner"`
	RunnerIPv6 string `json:"runner_ipv6,omitempty"`
}

func (scope *cloudScope) UnmarshalJSON(data []byte) error {
	type wireScope cloudScope
	decoder := json.NewDecoder(bytes.NewReader(data))
	decoder.DisallowUnknownFields()
	// Older shims include a launch nonce and unrelated service subnets.
	return decoder.Decode(&struct {
		*wireScope
		Instance any `json:"instance"`
		CloudRun any `json:"cloud_run"`
		Proxy    any `json:"managed_proxy"`
		Pods     any `json:"gke_pods"`
		Services any `json:"gke_services"`
		Private  any `json:"private_services"`
	}{wireScope: (*wireScope)(scope)})
}

func (scope cloudScope) validate() error {
	if scope.Version != 1 || scope.Stage == "" || scope.Box == "" {
		return fmt.Errorf("Cloud scope requires a supported version, stage, and Box identity")
	}
	runner, err := netip.ParsePrefix(scope.Runner)
	if err != nil || !runner.Addr().Is4() || runner.Bits() == 0 || runner != runner.Masked() {
		return fmt.Errorf("Cloud scope requires a canonical Runner IPv4 range")
	}
	if scope.RunnerIPv6 != "" {
		prefix, err := netip.ParsePrefix(scope.RunnerIPv6)
		if err != nil || prefix.Bits() != 64 || prefix != prefix.Masked() ||
			prefix.String() != scope.RunnerIPv6 || !globalEgressIPv6(prefix.Addr()) {
			return fmt.Errorf("Cloud scope requires a canonical public IPv6 /64 for the Runner")
		}
	}
	return nil
}

func (config *GvproxyConfig) preparePlatformScope() error {
	if config.CloudScope != nil {
		if err := config.CloudScope.validate(); err != nil {
			return err
		}
	}
	config.guard = platformGuard{cloud: config.CloudScope != nil, scope: config.CloudScope}
	return nil
}

func (guard platformGuard) checkLiveScope(ctx context.Context, dest netip.AddrPort) error {
	if guard.scope == nil {
		return fmt.Errorf("Cloud forwarding has no managed scope")
	}
	if dest.Addr().Is6() {
		uplink, err := guard.scope.ipv6Uplink(ctx)
		if err != nil {
			return err
		}
		if uplink != guard.uplink {
			return fmt.Errorf("Cloud IPv6 uplink changed")
		}
		return uplink.checkRoute(ctx, dest)
	}
	runner, err := netip.ParsePrefix(guard.scope.Runner)
	if err != nil {
		return err
	}
	interfaces, err := net.InterfaceAddrs()
	if err != nil {
		return fmt.Errorf("read Cloud host addresses: %w", err)
	}
	hasRunnerAddress := false
	for _, address := range interfaces {
		literal, _, _ := strings.Cut(address.String(), "/")
		ip, err := netip.ParseAddr(literal)
		if err != nil {
			return fmt.Errorf("invalid Cloud host interface address: %w", err)
		}
		if runner.Contains(ip.Unmap()) {
			hasRunnerAddress = true
			break
		}
	}
	if !hasRunnerAddress {
		return fmt.Errorf("Cloud host addresses do not match the Runner network")
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	return nil
}

const cloudScopeTimeout = time.Second

// Interface enumeration can block in the OS after the context expires.
// A late worker keeps its slot, never the caller or the policy lock.
var (
	controlScans  = make(chan struct{}, 4)
	deliveryScans = make(chan struct{}, 32)
	switchScans   = make(chan struct{}, 8)
)

func boundedScan(ctx context.Context, slots chan struct{}, check func(context.Context) error) error {
	ctx, cancel := context.WithTimeout(ctx, cloudScopeTimeout)
	defer cancel()
	if err := ctx.Err(); err != nil {
		return err
	}
	select {
	case slots <- struct{}{}:
	default:
		return fmt.Errorf("managed network scan capacity exhausted")
	}
	result := make(chan error, 1)
	go func() {
		defer func() { <-slots }()
		result <- check(ctx)
	}()
	select {
	case <-ctx.Done():
		return ctx.Err()
	case err := <-result:
		if ctx.Err() != nil {
			return ctx.Err()
		}
		deadline, _ := ctx.Deadline()
		if !time.Now().Before(deadline) {
			return context.DeadlineExceeded
		}
		return err
	}
}

// A connected UDP socket asks the kernel to select a route and source without
// emitting a packet. Cloud native sockets use the verified source and device.
var cloudIPv6Probe = netip.MustParseAddrPort("[2001:4860:4860::8888]:53")

type cloudIPv6Uplink struct {
	device string
	source netip.Addr
}

func (scope cloudScope) ipv6Uplink(ctx context.Context) (cloudIPv6Uplink, error) {
	prefix, err := netip.ParsePrefix(scope.RunnerIPv6)
	if err != nil {
		return cloudIPv6Uplink{}, fmt.Errorf("Runner network has no public IPv6 declaration")
	}
	probe, err := (&net.Dialer{}).DialContext(ctx, "udp6", cloudIPv6Probe.String())
	if err != nil {
		return cloudIPv6Uplink{}, fmt.Errorf("look up Runner IPv6 route: %w", err)
	}
	source := probe.LocalAddr().(*net.UDPAddr).AddrPort().Addr()
	_ = probe.Close()
	if !prefix.Contains(source) {
		return cloudIPv6Uplink{}, fmt.Errorf("IPv6 route selects a source outside the Runner network")
	}
	return locateCloudIPv6Uplink(source, netip.MustParsePrefix(scope.Runner))
}

func locateCloudIPv6Uplink(source netip.Addr, runner netip.Prefix) (cloudIPv6Uplink, error) {
	interfaces, err := net.Interfaces()
	if err != nil {
		return cloudIPv6Uplink{}, err
	}
	var uplink cloudIPv6Uplink
	for _, iface := range interfaces {
		if iface.Flags&net.FlagUp == 0 || iface.Flags&net.FlagLoopback != 0 {
			continue
		}
		addresses, err := iface.Addrs()
		if err != nil {
			return cloudIPv6Uplink{}, err
		}
		var hasSource, onRunnerNetwork bool
		for _, address := range addresses {
			ip, _, _ := strings.Cut(address.String(), "/")
			addr, err := netip.ParseAddr(ip)
			if err != nil {
				return cloudIPv6Uplink{}, err
			}
			hasSource = hasSource || addr == source
			onRunnerNetwork = onRunnerNetwork || runner.Contains(addr.Unmap())
		}
		if hasSource && onRunnerNetwork {
			if uplink.device != "" {
				return cloudIPv6Uplink{}, fmt.Errorf("IPv6 source has an ambiguous Runner interface")
			}
			uplink = cloudIPv6Uplink{device: iface.Name, source: source}
		}
	}
	if uplink.device == "" {
		return cloudIPv6Uplink{}, fmt.Errorf("IPv6 route does not use the Runner interface")
	}
	return uplink, nil
}
