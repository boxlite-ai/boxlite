package main

// forked_tcp.go — TCP forwarder with AllowNet filtering + SNI/Host inspection.
//
// Fork of gvisor-tap-vsock@v0.8.7/pkg/services/forwarder/tcp.go.
// Address grants can use the standard path unless a hostname denial or
// secret requires inspection. Bare hostname grants use HTTP on 80 and TLS
// on 443. Port-qualified rules can require inspection on other ports.
// Both paths bound upstream dials with dialSem.
//
// What the inspect path dials depends on what authorized the connection. An
// IP/CIDR match dials the address the guest chose (NAT applied, as upstream
// does). A hostname match dials the NAME: the gateway resolves it itself and
// the guest's destination address cannot select the upstream socket
// (egress_dialer.go). A secret host is MITM'd and likewise dialed by name.

import (
	"bufio"
	"context"
	"errors"
	"fmt"
	"io"
	"net"
	"net/netip"
	"sync"
	"time"

	"github.com/containers/gvisor-tap-vsock/pkg/tcpproxy"
	logrus "github.com/sirupsen/logrus"
	"gvisor.dev/gvisor/pkg/tcpip"
	"gvisor.dev/gvisor/pkg/tcpip/adapters/gonet"
	"gvisor.dev/gvisor/pkg/tcpip/stack"
	"gvisor.dev/gvisor/pkg/tcpip/transport/tcp"
	"gvisor.dev/gvisor/pkg/waiter"
)

// linkLocalSubnet is 169.254.0.0/16, parsed once at init (not per-packet).
var linkLocalSubnet tcpip.Subnet

type tcpRoute int

const (
	tcpRouteBlock tcpRoute = iota
	tcpRouteStandardForward
	tcpRouteInspect
)

func init() {
	_, linkLocalNet, err := net.ParseCIDR("169.254.0.0/16")
	if err != nil {
		panic("failed to parse link-local CIDR: " + err.Error())
	}
	var subnetErr error
	linkLocalSubnet, subnetErr = tcpip.NewSubnet(
		tcpip.AddrFromSlice(linkLocalNet.IP),
		tcpip.MaskFromBytes(linkLocalNet.Mask),
	)
	if subnetErr != nil {
		panic("failed to create link-local subnet: " + subnetErr.Error())
	}
}

func decideTCPRoute(destIP net.IP, destPort uint16, filter *AllowNetFilter, secretMatcher *SecretHostMatcher) tcpRoute {
	if filter.deniesAddress(destIP, destPort) {
		return tcpRouteBlock
	}
	if filter.requiresName(destPort) || secretMatcher != nil && destPort == 443 {
		return tcpRouteInspect
	}
	if filter.admitsAddress(destIP, destPort) {
		return tcpRouteStandardForward
	}
	if filter.policy != nil {
		if filter.policy.allow.needsName(destPort, false) {
			return tcpRouteInspect
		}
	} else if filter.HasHostnameRules() && (destPort == 80 || destPort == 443) {
		return tcpRouteInspect
	}
	return tcpRouteBlock
}

func resolveTCPDestination(localAddress tcpip.Address, nat map[tcpip.Address]tcpip.Address,
	natLock *sync.Mutex) (net.IP, tcpip.Address) {
	policyAddress := localAddress
	dialAddress := localAddress

	natLock.Lock()
	if replaced, ok := nat[localAddress]; ok {
		dialAddress = replaced
	}
	natLock.Unlock()

	return net.IP(policyAddress.AsSlice()), dialAddress
}

// tcpInspectRoute is the post-peek decision: what to do once the guest's
// SNI/Host is known.
type tcpInspectRoute int

const (
	tcpInspectBlock tcpInspectRoute = iota
	tcpInspectForward
	tcpInspectMitm
)

// tcpEgress says which destination the gateway dials for an allowed
// connection: the guest's address, or the peeked name.
type tcpEgress int

const (
	egressByAddress tcpEgress = iota
	egressByName
)

// decideTCPInspectRoute resolves a peeked connection. A secret host is MITM'd
// (HTTPS only) and dialed by name, so a credential never travels to an
// address the guest picked. Otherwise an IP/CIDR match forwards to the guest's
// address — the host.boxlite.internal NAT lives on that path — and a hostname
// match forwards by name. hostname is already canonical.
func decideTCPInspectRoute(observed observedName, destIP net.IP, destPort uint16,
	filter *AllowNetFilter, secretMatcher *SecretHostMatcher) (tcpInspectRoute, tcpEgress) {

	if filter.requiresName(destPort) && (observed.name == "" || filter.policy.deny.hostname(observed, destPort, true)) {
		return tcpInspectBlock, egressByAddress
	}
	if observed.tls && destPort == 443 && secretMatcher != nil && observed.name != "" && secretMatcher.Matches(observed.name) {
		return tcpInspectMitm, egressByName
	}
	if filter.admitsAddress(destIP, destPort) {
		return tcpInspectForward, egressByAddress
	}
	if filter.permitsName(observed, destPort) {
		return tcpInspectForward, egressByName
	}
	return tcpInspectBlock, egressByAddress
}

const (
	// tcpForwarderMaxInFlight bounds concurrent uncompleted TCP SYN handshakes
	// queued in gVisor's forwarder. Setting this to 320 (256 + 64 headroom over
	// maxInFlightUpstreamDials) lets bursty SYNs beyond the 256 dial limit enter
	// the forwarder handler and receive an immediate dialSem RST rather than
	// being silently dropped with ForwardMaxInFlightDrop, while gVisor still
	// deduplicates retransmitted SYNs per 4-tuple.
	tcpForwarderMaxInFlight = 320
)

// maxInFlightUpstreamDials caps concurrent in-flight upstream dials per
// forwarder across standard, inspect-forward, and MITM paths. Keeping
// tcpForwarderMaxInFlight above this limit reserves headroom for fast-reject
// RST handling once all 256 dial slots are occupied, preventing unbounded
// goroutines, endpoints, or host FDs (EMFILE).
var maxInFlightUpstreamDials = 256

var errUpstreamDialLimitReached = errors.New("TCP forwarder: upstream dial limit reached")

// acquireDialSlot performs a non-blocking acquire on dialSem. The returned
// release function is idempotent and safe to call eagerly after dial returns
// alongside a deferred fallback.
func acquireDialSlot(dialSem chan struct{}, dstIP any, dstPort uint16, hostname string) (func(), bool) {
	if dialSem == nil {
		return func() {}, true
	}
	select {
	case dialSem <- struct{}{}:
		released := false
		return func() {
			if !released {
				<-dialSem
				released = true
			}
		}, true
	default:
		fields := logrus.Fields{
			"dst_ip":   dstIP,
			"dst_port": dstPort,
			"limit":    cap(dialSem),
		}
		if hostname != "" {
			fields["hostname"] = hostname
		}
		logrus.WithFields(fields).Warn("TCP forwarder: upstream dial limit reached, rejecting connection")
		return nil, false
	}
}

func TCPWithFilter(s *stack.Stack, nat map[tcpip.Address]tcpip.Address,
	natLock *sync.Mutex, ec2MetadataAccess bool, snapshot snapshotSource,
	ca *BoxCA, secretMatcher *SecretHostMatcher, flows *networkWork) *tcp.Forwarder {

	dialSem := make(chan struct{}, maxInFlightUpstreamDials)

	return tcp.NewForwarder(s, 0, tcpForwarderMaxInFlight, func(r *tcp.ForwarderRequest) {
		if !flows.enter() {
			r.Complete(true)
			return
		}
		defer flows.workers.Done()
		current := snapshot()
		if current.ingressClosed() || (current.recoveryGate != nil && current.state != "confirmed") {
			r.Complete(true)
			return
		}
		filter, dialer := current.filter, current.dialer
		localAddress := r.ID().LocalAddress

		if !ec2MetadataAccess && linkLocalSubnet.Contains(localAddress) {
			r.Complete(true)
			return
		}

		// Policy checks must see the pre-NAT destination (for example the host alias IP),
		// while the actual outbound dial uses any NAT-translated address (for example 127.0.0.1).
		destIP, dialAddress := resolveTCPDestination(localAddress, nat, natLock)
		destPort := r.ID().LocalPort
		original, _ := netip.AddrFromSlice(destIP)
		translated, _ := netip.AddrFromSlice(dialAddress.AsSlice())
		if dialer.guard.denies(original) || dialer.guard.denies(translated) ||
			(original.Unmap().Is6() && !dialer.nativeEligible(original)) {
			r.Complete(true)
			return
		}
		target := egressTarget{
			PolicyIP:     original.Unmap(),
			ConnectionIP: translated.Unmap(),
			Port:         destPort,
			Protocol:     "tcp",
		}

		// Check NAT before SNI inspection can replace the original address.
		if current.proxyDNS != nil && target.ConnectionIP.IsLoopback() {
			r.Complete(true)
			return
		}
		switch decideTCPRoute(destIP, destPort, filter, secretMatcher) {
		case tcpRouteStandardForward:
			standardForward(flows.ctx, r, dialer.byAddress(target), dialer.setup, dialSem)
			return
		case tcpRouteInspect:
			inspectAndForward(flows.ctx, r, target, filter, dialer, ca, secretMatcher, dialSem)
			return
		default:
			// No matching rule: block
			logrus.WithFields(logrus.Fields{
				"dst_ip":   destIP,
				"dst_port": destPort,
			}).Info("allowNet TCP: blocked (no matching rule)")
			r.Complete(true) // RST
		}
	})
}

// standardForward dials upstream before accepting the guest SYN so dial
// failures return a real RST (ECONNREFUSED) to the guest. The dialSem slot is
// acquired non-blockingly before dialing and released immediately once dial
// returns, before endpoint creation or relay begins.
func standardForward(ctx context.Context, r *tcp.ForwarderRequest, dial upstreamDial, setup *routeWork, dialSem chan struct{}) {
	releaseDialSlot, ok := acquireDialSlot(dialSem, r.ID().LocalAddress, r.ID().LocalPort, "")
	if !ok {
		r.Complete(true)
		return
	}
	defer releaseDialSlot()

	dialCtx, cancel := context.WithTimeout(ctx, upstreamDialTimeout)
	outbound, err := dial(dialCtx)
	cancel()
	releaseDialSlot()
	if err != nil {
		logrus.Tracef("outbound dial = %v", err)
		r.Complete(true)
		return
	}

	var wq waiter.Queue
	ep, tcpErr := r.CreateEndpoint(&wq)
	if tcpErr != nil {
		outbound.Close()
		r.Complete(true)
		if _, ok := tcpErr.(*tcpip.ErrConnectionRefused); ok {
			logrus.Debugf("r.CreateEndpoint() = %v", tcpErr)
		} else {
			logrus.Errorf("r.CreateEndpoint() = %v", tcpErr)
		}
		return
	}
	r.Complete(false)

	// CreateEndpoint waits for the guest ACK. Never hold up a switch on
	// that ACK, or hand a retired tunnel to a newly connected guest.
	if setup != nil && !setup.acceptStream() {
		ep.Abort()
		outbound.Close()
		return
	}

	remote := tcpproxy.DialProxy{
		DialContext: func(_ context.Context, _, _ string) (net.Conn, error) {
			return outbound, nil
		},
	}
	guest := gonet.NewTCPConn(&wq, ep)
	bindCloudPeer(outbound, guest)
	remote.HandleConnContext(ctx, guest)
}

// inspectAndForward: Accept → Peek SNI/Host → decide → Dial → relay.
// The flow is reversed from upstream because we need to read from the guest
// before deciding whether, and where, to connect. dialSem is only acquired
// around the upstream dial itself and never held during peek or relay.
func inspectAndForward(ctx context.Context, r *tcp.ForwarderRequest, target egressTarget,
	filter *AllowNetFilter, dialer *egressDialer, ca *BoxCA, secretMatcher *SecretHostMatcher,
	dialSem chan struct{}) {
	destIP := net.IP(target.PolicyIP.AsSlice())
	destPort := target.Port
	// Step 1: Accept TCP from guest first (reversed from upstream)
	var wq waiter.Queue
	ep, tcpErr := r.CreateEndpoint(&wq)
	r.Complete(false)
	if tcpErr != nil {
		if _, ok := tcpErr.(*tcpip.ErrConnectionRefused); ok {
			logrus.Debugf("r.CreateEndpoint() = %v", tcpErr)
		} else {
			logrus.Errorf("r.CreateEndpoint() = %v", tcpErr)
		}
		return
	}
	guestConn := gonet.NewTCPConn(&wq, ep)
	stop := context.AfterFunc(ctx, func() { ep.Abort() })
	defer stop()

	// Step 2: Peek to extract hostname (non-consuming read via bufio.Reader).
	// Canonicalized once here; an IP literal in SNI/Host becomes "" and can
	// only be authorized by an IP rule.
	br := bufio.NewReaderSize(guestConn, 16384)
	if err := guestConn.SetReadDeadline(time.Now().Add(upstreamDialTimeout)); err != nil {
		guestConn.Close()
		return
	}
	observed := inspectName(br, filter)
	if err := guestConn.SetReadDeadline(time.Time{}); err != nil {
		guestConn.Close()
		return
	}
	hostname := observed.name
	target.Hostname = hostname

	// Step 3: One decision, covering every outcome. Wrapping the guest here
	// rather than once per branch keeps the peeked bytes replayable on
	// whichever branch runs.
	bufferedGuest := &bufferedConn{Conn: guestConn, reader: br}
	route, egress := decideTCPInspectRoute(observed, destIP, destPort, filter, secretMatcher)

	var dial upstreamDial
	var dst string
	if egress == egressByName {
		dial = dialer.byName(target)
		dst = fmt.Sprintf("%s:%d", hostname, destPort)
	} else {
		dial = dialer.byAddress(target)
		dst = target.address()
	}
	fields := logrus.Fields{
		"dst":      dst,
		"dst_ip":   destIP,
		"hostname": hostname,
		"egress":   egressName(egress),
	}

	switch route {
	case tcpInspectMitm:
		secrets := secretMatcher.SecretsForHost(hostname)
		logrus.WithFields(logrus.Fields{
			"hostname":    hostname,
			"num_secrets": len(secrets),
		}).Debug("MITM: intercepting for secret injection")
		boundedDial := func(ctx context.Context) (net.Conn, error) {
			releaseDialSlot, ok := acquireDialSlot(dialSem, destIP, destPort, hostname)
			if !ok {
				return nil, errUpstreamDialLimitReached
			}
			defer releaseDialSlot()
			return dial(ctx)
		}
		mitmAndForwardContext(ctx, bufferedGuest, hostname, boundedDial, ca, secrets)
		return
	case tcpInspectForward:
		logrus.WithFields(fields).Debug("allowNet TCP: allowed")
	default:
		logrus.WithFields(fields).Info("allowNet TCP: blocked (no matching IP or hostname rule)")
		guestConn.Close()
		return
	}

	releaseDialSlot, ok := acquireDialSlot(dialSem, destIP, destPort, hostname)
	if !ok {
		guestConn.Close()
		return
	}
	defer releaseDialSlot()

	// Both bound dialers own the setup deadline, including MITM redials.
	outbound, err := dial(ctx)
	releaseDialSlot()
	if err != nil {
		logrus.WithFields(fields).WithField("error", err).Trace("allowNet TCP: upstream dial failed")
		guestConn.Close()
		return
	}

	bindCloudPeer(outbound, guestConn)
	// Step 5: Relay using tcpproxy.DialProxy (same as standardForward). The
	// bufio.Reader wrapper replays the peeked bytes as DialProxy copies
	// guest→server.
	remote := tcpproxy.DialProxy{
		DialContext: func(_ context.Context, _, _ string) (net.Conn, error) {
			return outbound, nil
		},
	}
	remote.HandleConnContext(ctx, bufferedGuest)
}

func egressName(e tcpEgress) string {
	if e == egressByName {
		return "by-name"
	}
	return "by-address"
}

// bufferedConn wraps a net.Conn with a bufio.Reader for Read operations.
// This ensures peeked bytes (from SNI/Host inspection) are replayed to the
// upstream server during the relay phase.
type bufferedConn struct {
	net.Conn
	reader io.Reader
}

func (c *bufferedConn) Read(p []byte) (int, error) {
	return c.reader.Read(p)
}
