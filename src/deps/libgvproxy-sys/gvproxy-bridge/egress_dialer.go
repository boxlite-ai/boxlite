package main

// egress_dialer.go — checked destinations and the selected TCP transport.
//
// A hostname rule authorizes a NAME, never an address the guest chose. Once
// SNI/Host inspection (forked_tcp.go) has matched the name, the gateway
// resolves it through the captured route and dials what it gets; the
// guest's destination IP cannot select the upstream socket. The hostname is
// the authorization input: a guest that edits /etc/hosts or hard-codes an
// attacker's address while presenting an allowed SNI still lands on the real
// host, and a destination whose address changes after the box started is
// reached at its new address once the short positive DNS cache TTL expires
// (dnsPositiveCacheTTL = 20s; errors and empty answers are never cached).
//
// Address-authorized flows retain the guest's pre-NAT policy address and
// dial the translated address. Both paths enter the same transport boundary.

import (
	"context"
	"errors"
	"fmt"
	"net"
	"net/netip"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	logrus "github.com/sirupsen/logrus"
)

// resolveFunc looks up a name using the host or managed resolver.
type resolveFunc func(ctx context.Context, host string) ([]net.IP, error)

// dialFunc is the socket seam, shaped like net.Dialer.DialContext.
type dialFunc func(ctx context.Context, network, addr string) (net.Conn, error)

// egressTarget separates the business destination from its approved socket
// address. A transport receives a literal address and must not resolve
// Hostname again; PolicyIP retains the guest's address before NAT or DNS.
type egressTarget struct {
	Hostname     string
	PolicyIP     netip.Addr
	ConnectionIP netip.Addr
	Port         uint16
	Protocol     string
}

func (t egressTarget) address() string {
	return net.JoinHostPort(t.ConnectionIP.String(), strconv.Itoa(int(t.Port)))
}

// connectFunc must honor context cancellation and release setup resources on
// failure. A successful connection becomes the forwarder's responsibility.
type connectFunc func(context.Context, egressTarget) (net.Conn, error)

// upstreamDial is what the TCP forwarder and the MITM proxy consume: a dial
// already bound to one destination, so neither needs to know whether that
// destination is a name or an address.
type upstreamDial func(ctx context.Context) (net.Conn, error)

// egressDialer owns controlled resolution and one selected transport. Configure
// its seams before publishing it to forwarders; flows retain that instance.
type egressDialer struct {
	tunneled      bool
	guard         platformGuard
	nativeReady   func() bool
	nativeSubnet  netip.Prefix
	resolveFamily familyResolver
	flows         *udpFlowPool
	enabled       func() bool
	filter        *AllowNetFilter // an IP/CIDR rule may re-admit an address unroutableEgress refuses
	boxSubnet     *net.IPNet      // the virtual network itself is never a by-name destination
	resolve       resolveFunc
	dial          dialFunc
	connect       connectFunc // nil selects the direct socket dialer
	setup         *routeWork
	diagnostic    *atomic.Pointer[proxyFailure]
}

const (
	// Each dialer reuses positive answers from its selected resolver for this TTL.
	dnsPositiveCacheTTL = 20 * time.Second

	// All address families share this per-dialer entry limit.
	dnsPositiveCacheMaxEntries = 256
)

func (transport egressTransport) newDialer(filter *AllowNetFilter, subnet string) (*egressDialer, error) {
	_, boxSubnet, err := net.ParseCIDR(subnet)
	if err != nil {
		return nil, fmt.Errorf("egress dialer: parse box subnet %q: %w", subnet, err)
	}
	if transport.resolve == nil {
		transport.resolve = systemResolve
	}
	if transport.resolveFamily == nil {
		transport.resolveFamily = hostResolver.LookupIP
	}
	if transport.dial == nil {
		transport.dial = (&net.Dialer{Timeout: upstreamDialTimeout}).DialContext
	}
	cache := newDNSPositiveCache(transport.resolve, dnsPositiveCacheTTL, dnsPositiveCacheMaxEntries)
	return &egressDialer{
		filter:        filter,
		boxSubnet:     boxSubnet,
		resolve:       cache.lookup,
		resolveFamily: cache.byFamily(transport.resolveFamily),
		dial:          transport.dial,
		connect:       transport.connect,
	}, nil
}

type dnsCacheEntry struct {
	ips       []net.IP
	expiresAt time.Time
}

// dnsPositiveCache caches successful, non-empty DNS lookups for a short
// TTL. Errors and empty answers are never cached. SSRF/allowlist validation
// still runs in egressDialer.candidates on every connection.
type dnsPositiveCache struct {
	mu         sync.Mutex
	entries    map[string]dnsCacheEntry
	ttl        time.Duration
	maxEntries int
	now        func() time.Time
	resolve    resolveFunc
}

func newDNSPositiveCache(resolve resolveFunc, ttl time.Duration, maxEntries int) *dnsPositiveCache {
	return &dnsPositiveCache{
		entries:    make(map[string]dnsCacheEntry),
		ttl:        ttl,
		maxEntries: maxEntries,
		now:        time.Now,
		resolve:    resolve,
	}
}

func (c *dnsPositiveCache) lookup(ctx context.Context, host string) ([]net.IP, error) {
	return c.lookupKey(ctx, strings.ToLower(host), host, c.resolve)
}

// Keep A and AAAA independent so a partial answer never hides a retry.
// All query types share the dialer's entry limit.
func (c *dnsPositiveCache) byFamily(resolve familyResolver) familyResolver {
	return func(ctx context.Context, family, host string) ([]net.IP, error) {
		key := family + "\x00" + strings.ToLower(host)
		return c.lookupKey(ctx, key, host, func(ctx context.Context, host string) ([]net.IP, error) {
			return resolve(ctx, family, host)
		})
	}
}

func (c *dnsPositiveCache) lookupKey(ctx context.Context, key, host string, resolve resolveFunc) ([]net.IP, error) {
	now := c.now()

	c.mu.Lock()
	if entry, ok := c.entries[key]; ok {
		if now.Before(entry.expiresAt) {
			ips := cloneIPs(entry.ips)
			c.mu.Unlock()
			return ips, nil
		}
		delete(c.entries, key)
	}
	c.mu.Unlock()

	ips, err := resolve(ctx, host)
	if err != nil || len(ips) == 0 || ctx.Err() != nil {
		return ips, err
	}

	now = c.now()
	c.mu.Lock()
	if c.maxEntries > 0 {
		if _, exists := c.entries[key]; !exists && len(c.entries) >= c.maxEntries {
			c.evictOneLocked(now)
		}
		c.entries[key] = dnsCacheEntry{
			ips:       cloneIPs(ips),
			expiresAt: now.Add(c.ttl),
		}
	}
	c.mu.Unlock()

	return cloneIPs(ips), nil
}

func (c *dnsPositiveCache) evictOneLocked(now time.Time) {
	var oldestKey string
	var oldestExpiry time.Time
	for k, e := range c.entries {
		if !now.Before(e.expiresAt) {
			delete(c.entries, k)
			return
		}
		if oldestKey == "" || e.expiresAt.Before(oldestExpiry) {
			oldestKey = k
			oldestExpiry = e.expiresAt
		}
	}
	if oldestKey != "" {
		delete(c.entries, oldestKey)
	}
}

func cloneIPs(src []net.IP) []net.IP {
	dst := make([]net.IP, len(src))
	for i, ip := range src {
		if ip != nil {
			cp := make(net.IP, len(ip))
			copy(cp, ip)
			dst[i] = cp
		}
	}
	return dst
}

// Local links use the host resolver. Managed links use configured DNS endpoints.
var hostResolver = &net.Resolver{PreferGo: false}

// The local fallback is replaceable so tests can detect lookups during startup.
var systemResolve resolveFunc = func(ctx context.Context, host string) ([]net.IP, error) {
	addrs, err := hostResolver.LookupIPAddr(ctx, host)
	if err != nil {
		return nil, err
	}
	ips := make([]net.IP, 0, len(addrs))
	for _, a := range addrs {
		ips = append(ips, a.IP)
	}
	return ips, nil
}

// byName binds a hostname-authorized destination for the forwarder.
func (d *egressDialer) byName(target egressTarget) upstreamDial {
	return func(ctx context.Context) (net.Conn, error) {
		return d.DialHost(ctx, target)
	}
}

// byAddress binds an address-authorized destination (an IP/CIDR match, or
// the NAT-translated host alias), dialed exactly as the guest addressed it.
func (d *egressDialer) byAddress(target egressTarget) upstreamDial {
	return func(ctx context.Context) (net.Conn, error) {
		ctx, cancel := context.WithTimeout(ctx, upstreamDialTimeout)
		defer cancel()
		if d.filter.requiresName(target.Port) {
			ips, err := d.candidates(ctx, target.Hostname, target.Port)
			if err != nil {
				return nil, err
			}
			for _, ip := range ips {
				if ip.Equal(net.IP(target.ConnectionIP.AsSlice())) {
					return d.dialCheckedTCP(ctx, target)
				}
			}
			return nil, fmt.Errorf("hostname does not resolve to the approved destination")
		}
		return d.dialCheckedTCP(ctx, target)
	}
}

func (d *egressDialer) dialCheckedTCP(ctx context.Context, target egressTarget) (net.Conn, error) {
	conn, err := d.dialTarget(ctx, "tcp", target)
	d.recordDiagnostic(ctx, businessProxyDiagnostic(err))
	return conn, err
}

func (d *egressDialer) dialTarget(ctx context.Context, network string, target egressTarget) (net.Conn, error) {
	if d.setup != nil {
		pending, done, err := d.setup.begin(ctx)
		if err != nil {
			return nil, err
		}
		defer done()
		ctx = pending
	}
	target.ConnectionIP = target.ConnectionIP.Unmap()
	target.PolicyIP = target.PolicyIP.Unmap()
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if target.PolicyIP.Is6() && !d.nativeEligible(target.PolicyIP) {
		return nil, fmt.Errorf("native IPv6 unavailable")
	}
	if (d.enabled != nil && !d.enabled()) || d.guard.denies(target.PolicyIP) || d.guard.denies(target.ConnectionIP) ||
		(target.ConnectionIP.Is6() && !d.nativeEligible(target.ConnectionIP)) ||
		d.filter.deniesAddress(target.ConnectionIP.AsSlice(), target.Port) {
		return nil, fmt.Errorf("egress destination denied")
	}
	if target.Protocol != "udp" {
		target.Protocol = "tcp"
	}
	if d.nativeReady != nil || target.ConnectionIP.Is6() || d.guard.cloud || target.Protocol == "udp" {
		network = socketFamily(target.Protocol, target.ConnectionIP)
	}
	return d.scopedDial(ctx, target, func() (net.Conn, error) {
		if d.guard.cloud && target.ConnectionIP.Is6() && !d.tunneled {
			if d.connect != nil {
				return nil, fmt.Errorf("connector does not support managed source binding")
			}
			return d.guard.uplink.dial(ctx, network, target.address())
		}
		if d.connect != nil {
			return d.connect(ctx, target)
		}
		return d.dial(ctx, network, target.address())
	})
}

// DialHost resolves hostname on the host, drops addresses the box must not
// reach, and dials the survivors in order until one connects.
func (d *egressDialer) DialHost(ctx context.Context, target egressTarget) (net.Conn, error) {
	// One bound for the whole operation: the host lookup plus every candidate
	// dial. It lives here rather than at the call site because the MITM path
	// hands this dial to http.Transport, whose DialContext carries only the
	// proxied request's context — without this, a stalled resolver, or several
	// candidates each taking the dialer's own timeout, would have no ceiling.
	// Cancelling on return does not affect a connection already established.
	ctx, cancel := context.WithTimeout(ctx, upstreamDialTimeout)
	defer cancel()

	deadline, _ := ctx.Deadline() // always set: WithTimeout above just set one

	ips, err := d.candidates(ctx, target.Hostname, target.Port)
	if err != nil {
		return nil, err
	}
	var lastErr error
	var diagnostic proxyFailure
	for i, ip := range ips {
		if errors.Is(lastErr, errProxyCandidate) && proxySetupError(ctx, nil) != nil {
			break
		}
		if err := ctx.Err(); err != nil {
			if lastErr == nil {
				lastErr = err
			}
			break
		}
		attemptCtx, cancelAttempt := context.WithDeadline(ctx,
			candidateDeadline(time.Now(), deadline, len(ips)-i))
		target.ConnectionIP, _ = netip.AddrFromSlice(ip)
		target.ConnectionIP = target.ConnectionIP.Unmap()
		conn, err := d.dialTarget(attemptCtx, "tcp4", target)
		cancelAttempt()
		if err == nil {
			return conn, nil
		}
		lastErr = err
		if code := businessProxyDiagnostic(err); code != "" {
			diagnostic = code
		}
		var failure proxyFailure
		if !errors.Is(err, errProxyCandidate) && errors.As(err, &failure) {
			break
		}
	}
	if errors.Is(lastErr, errProxyCandidate) {
		lastErr = proxySetupError(ctx, lastErr)
	}
	d.recordDiagnostic(ctx, diagnostic)
	return nil, fmt.Errorf("dial %s:%d: %w", target.Hostname, target.Port, lastErr)
}

func (d *egressDialer) recordDiagnostic(ctx context.Context, code proxyFailure) {
	if d.diagnostic != nil && code != "" && ctx.Err() != context.Canceled {
		d.diagnostic.Store(&code)
	}
}

// minCandidateDialWindow is net/dial.go's saneMinimum and means the same
// thing: below it, a few candidates with a usable window beat every candidate
// with a hopeless one, and the deadline cuts the list short. A var so a test
// can shrink it and observe the split without spending seconds of wall clock.
var minCandidateDialWindow = 2 * time.Second

// candidateDeadline gives one resolved address its share of what is left of
// the operation deadline, the way net.dialSerial splits a multi-address dial
// (go/src/net/dial.go:659, partialDeadline at :269). One deadline shared by
// every candidate instead lets a blackholed address — accepting nothing,
// refusing nothing — spend the whole budget, so each healthy address behind it
// is dialed with a context that is already done.
//
// The share is recomputed against the addresses still to try, so a candidate
// that fails fast hands its unused time to the rest.
func candidateDeadline(now, deadline time.Time, remaining int) time.Time {
	left := deadline.Sub(now)
	share := left / time.Duration(remaining)
	if share < minCandidateDialWindow {
		share = minCandidateDialWindow
		if left < minCandidateDialWindow {
			share = left
		}
	}
	return now.Add(share)
}

func (d *egressDialer) candidates(ctx context.Context, hostname string, port uint16) ([]net.IP, error) {
	resolved, err := d.lookup(ctx, hostname)
	if err != nil {
		return nil, fmt.Errorf("resolve %s: %w", hostname, err)
	}
	var ips []net.IP
	for _, ip := range resolved {
		address, ok := netip.AddrFromSlice(ip)
		address = address.Unmap()
		if !ok || d.guard.denies(address) || (address.Is6() && !d.nativeEligible(address)) {
			continue
		}
		if address.Is6() {
			if !d.filter.deniesAddress(ip, port) {
				ips = append(ips, ip)
			}
			continue
		}
		ip4 := ip.To4()
		if reason, refused := d.refuses(ip4, port); refused {
			logrus.WithFields(logrus.Fields{
				"hostname": hostname,
				"resolved": ip4,
				"reason":   reason,
			}).Info("allowNet TCP: blocked (resolved address unroutable)")
			continue
		}
		ips = append(ips, ip4)
	}
	if len(ips) == 0 {
		return nil, fmt.Errorf("resolve %s: no dialable address", hostname)
	}
	return ips, nil
}

// refuses decides whether a resolved address may be dialed on the guest's
// behalf.
//
// The box's own subnet is never dialable by name: a name pointing at the
// gateway or the host alias would turn a hostname rule into a route back into
// the virtual network.
//
// Link-local is refused for every box, with or without an allow_net and
// whatever the rules say. The guest-addressed path blocks 169.254.0.0/16
// outright before any rule is consulted (forked_tcp.go, and Ec2MetadataAccess
// is never enabled), so a by-name dial must not be the one way to IMDS — not
// in secrets-only mode where there is no filter to consult, and not through an
// explicit CIDR rule either.
//
// The remaining classes unroutableEgress lists are refused only under an
// allow_net, since a box without one has unrestricted egress and reaches those
// addresses directly anyway, and an explicit IP or CIDR rule re-admits them:
// listing 10.0.0.0/8 next to db.example.internal is how a private destination
// is meant to be granted.
func (d *egressDialer) refuses(ip net.IP, port uint16) (reason string, refused bool) {
	if d.filter.deniesAddress(ip, port) {
		return "explicit-deny", true
	}
	if d.boxSubnet.Contains(ip) {
		return "box-subnet", true
	}
	if ip.IsLinkLocalUnicast() {
		return "link-local", true
	}
	if d.filter == nil {
		return "", false
	}
	reason, refused = unroutableEgress(ip)
	if refused && d.filter.explicitAddress(ip, port) {
		return "", false
	}
	return reason, refused
}

// unroutableEgress classifies the IPv4 ranges a hostname must not silently
// resolve into: a public name that answers with a private, loopback or
// metadata address would otherwise turn "allow api.example.com" into access
// to the host's own network (the SSRF shape Smokescreen and every sandbox
// proxy guard against).
func unroutableEgress(ip net.IP) (reason string, refused bool) {
	switch {
	case ip.IsUnspecified() || ip[0] == 0:
		return "unspecified", true
	case ip.IsLoopback():
		return "loopback", true
	case ip.IsPrivate():
		return "private", true
	case ip.IsLinkLocalUnicast():
		return "link-local", true
	case ip[0] == 100 && ip[1]&0xc0 == 64:
		return "cgnat", true
	case ip.IsMulticast():
		return "multicast", true
	case ip.Equal(net.IPv4bcast):
		return "broadcast", true
	}
	return "", false
}
