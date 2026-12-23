package main

import (
	"bytes"
	"context"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"net"
	"net/netip"
	"strings"
	"time"
)

var (
	gcpDNS = netip.MustParseAddrPort("169.254.169.254:53")
	// Private and restricted Google API VIPs in both address families.
	// https://cloud.google.com/vpc/docs/configure-private-google-access
	gcpPrivateAccess = []netip.Prefix{
		netip.MustParsePrefix("199.36.153.8/30"),
		netip.MustParsePrefix("2600:2d00:2:2000::/56"),
		netip.MustParsePrefix("199.36.153.4/30"),
		netip.MustParsePrefix("2600:2d00:2:1000::/56"),
	}
)

// Cloud scope comes from the Runner's deployment, independently of Box policy.
type cloudScope struct {
	Version         int    `json:"version"`
	Stage           string `json:"stage"`
	Box             string `json:"box"`
	Instance        string `json:"instance"`
	Runner          string `json:"runner"`
	RunnerIPv6      string `json:"runner_ipv6,omitempty"`
	CloudRun        string `json:"cloud_run"`
	ManagedProxy    string `json:"managed_proxy"`
	GKEPods         string `json:"gke_pods"`
	GKEServices     string `json:"gke_services"`
	PrivateServices string `json:"private_services"`
}

func (scope *cloudScope) UnmarshalJSON(data []byte) error {
	type wireScope cloudScope
	decoder := json.NewDecoder(bytes.NewReader(data))
	decoder.DisallowUnknownFields()
	return decoder.Decode((*wireScope)(scope))
}

func (scope cloudScope) prefixes() ([]netip.Prefix, error) {
	if scope.Version != 1 || scope.Stage == "" || scope.Box == "" {
		return nil, fmt.Errorf("Cloud scope requires a supported version, stage, and Box identity")
	}
	if decoded, err := hex.DecodeString(scope.Instance); err != nil || len(decoded) != 16 {
		return nil, fmt.Errorf("Cloud scope requires a launch instance identity")
	}
	var prefixes []netip.Prefix
	for _, value := range []string{scope.Runner, scope.CloudRun, scope.ManagedProxy, scope.GKEPods, scope.GKEServices, scope.PrivateServices} {
		prefix, err := netip.ParsePrefix(value)
		if err != nil || !prefix.Addr().Is4() || prefix.Bits() == 0 || prefix != prefix.Masked() {
			return nil, fmt.Errorf("Cloud scope requires canonical IPv4 ranges for every managed resource")
		}
		prefixes = append(prefixes, prefix)
	}
	if scope.RunnerIPv6 != "" {
		prefix, err := netip.ParsePrefix(scope.RunnerIPv6)
		if err != nil || prefix.Bits() != 64 || prefix != prefix.Masked() ||
			prefix.String() != scope.RunnerIPv6 || !globalEgressIPv6(prefix.Addr()) {
			return nil, fmt.Errorf("Cloud scope requires a canonical public IPv6 /64 for the Runner")
		}
		prefixes = append(prefixes, prefix)
	}
	return prefixes, nil
}

func cloudLocalPrefixes() ([]netip.Prefix, error) {
	interfaces, err := net.InterfaceAddrs()
	if err != nil {
		return nil, fmt.Errorf("read Cloud host addresses: %w", err)
	}
	var prefixes []netip.Prefix
	for _, address := range interfaces {
		literal, _, _ := strings.Cut(address.String(), "/")
		ip, err := netip.ParseAddr(literal)
		if err != nil {
			return nil, fmt.Errorf("invalid Cloud host interface address: %w", err)
		}
		ip = ip.WithZone("").Unmap()
		prefixes = append(prefixes, netip.PrefixFrom(ip, ip.BitLen()))
	}
	return prefixes, nil
}

func (config *GvproxyConfig) preparePlatformScope() error {
	guard, err := compilePlatformGuard(config.CloudScope != nil, config.Subnet)
	if err != nil {
		return err
	}
	if scope := config.CloudScope; scope != nil {
		prefixes, err := scope.prefixes()
		if err != nil {
			return err
		}
		local, err := cloudLocalPrefixes()
		if err != nil {
			return err
		}
		guard.protected = append(guard.protected, gcpPrivateAccess...)
		guard.protected = append(guard.protected, prefixes...)
		guard.protected = append(guard.protected, local...)
		guard.scope = scope
		config.cloudResolvers = []netip.AddrPort{gcpDNS}
	}
	config.guard = guard
	return nil
}

func (guard platformGuard) checkLiveScope(ctx context.Context, dest netip.AddrPort, resolver bool) error {
	if guard.scope == nil {
		return fmt.Errorf("Cloud forwarding has no managed scope")
	}
	runner, err := netip.ParsePrefix(guard.scope.Runner)
	if err != nil {
		return err
	}
	local, err := cloudLocalPrefixes()
	if err != nil {
		return err
	}
	hasRunnerAddress := false
	for _, prefix := range local {
		hasRunnerAddress = hasRunnerAddress || runner.Contains(prefix.Addr())
		if !resolver && prefix.Contains(dest.Addr()) {
			return fmt.Errorf("Cloud destination is assigned to the Runner")
		}
	}
	if !hasRunnerAddress {
		return fmt.Errorf("Cloud host addresses do not match the Runner network")
	}
	if !resolver && guard.denies(dest.Addr()) {
		return fmt.Errorf("Cloud destination denied by platform")
	}
	if err := ctx.Err(); err != nil {
		return err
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
		if err != nil {
			return err
		}
		deadline, _ := ctx.Deadline()
		if !time.Now().Before(deadline) {
			return context.DeadlineExceeded
		}
		return ctx.Err()
	}
}

// The timeout also closes the relay when a host interface or route check is stuck.
func withCloudScope(ctx context.Context, check func(context.Context) error, onFailure func()) error {
	err := boundedScan(ctx, deliveryScans, check)
	if err != nil && onFailure != nil {
		onFailure()
	}
	return err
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
