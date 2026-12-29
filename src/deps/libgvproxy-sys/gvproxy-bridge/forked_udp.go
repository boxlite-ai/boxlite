package main

// forked_udp.go — UDP forwarding gated by the allow_net allowlist.
//
// IPv4 uses the upstream forwarder. IPv6 uses the same UDPProxy
// with a connected endpoint and native source checks.
//
// Traffic that never reaches here: upstream's DNS server (bound to
// GatewayIP:53, services.go:62) and DHCP (bound to :67, dhcp.go:93) are
// registered endpoints, and gVisor's demuxer matches those before falling back
// to this default handler (gvisor stack/nic.go:863-871). The global mode gate
// precedes endpoint demultiplexing, so disabled mode also blocks those services.
// In enabled mode, DNS stays outside allow_net destination matching.

import (
	"context"
	"net"
	"net/netip"
	"sync"

	"github.com/containers/gvisor-tap-vsock/pkg/services/forwarder"
	logrus "github.com/sirupsen/logrus"
	"gvisor.dev/gvisor/pkg/tcpip"
	"gvisor.dev/gvisor/pkg/tcpip/header"
	"gvisor.dev/gvisor/pkg/tcpip/stack"
)

// UDPWithFilter applies pre-NAT policy, then chooses the snapshot's relay.
func UDPWithFilter(s *stack.Stack, nat map[tcpip.Address]tcpip.Address,
	natLock *sync.Mutex, snapshot snapshotSource, flows *networkWork) func(stack.TransportEndpointID, *stack.PacketBuffer) bool {

	upstream := forwarder.UDPWithWorkers(s, nat, natLock, &flows.workers)
	blocked := newBlockedDestinationLog()
	return func(id stack.TransportEndpointID, pkt *stack.PacketBuffer) bool {
		if !flows.enter() {
			return true
		}
		defer flows.workers.Done()
		current := snapshot()
		if current.ingressClosed() {
			return true
		}
		filter := current.filter
		if current.recoveryGate != nil {
			if current.udpRelay == nil || current.state != "confirmed" ||
				linkLocalSubnet.Contains(id.LocalAddress) || id.LocalAddress == header.IPv4Broadcast {
				return true
			}
			if filter != nil && !udpDestinationAllowed(id.LocalAddress, id.LocalPort, filter) {
				blocked.note(id.LocalAddress, id.LocalPort)
				return true
			}
			return current.udpRelay.handle(id, pkt)
		}
		dialer := current.dialer
		if id.LocalAddress.Len() == 16 {
			if dialer == nil || dialer.nativeUDP == nil || !udpDestinationAllowed(id.LocalAddress, id.LocalPort, filter) {
				return true
			}
			ip, translated := resolveTCPDestination(id.LocalAddress, nat, natLock)
			original, _ := netip.AddrFromSlice(ip)
			peer, _ := netip.AddrFromSlice(translated.AsSlice())
			target := egressTarget{PolicyIP: original.Unmap(), ConnectionIP: peer.Unmap(), Port: id.LocalPort, Protocol: "udp"}
			if dialer.guard.denies(target.PolicyIP) || dialer.guard.denies(target.ConnectionIP) {
				return true
			}
			dialer.nativeUDP.forward(s, id, pkt, target, &flows.workers, func(ctx context.Context, destination egressTarget) (net.Conn, error) {
				return dialer.dialTarget(ctx, "udp", destination)
			})
			return true
		}

		// Policy sees the pre-NAT destination, matching the TCP path
		// (resolveTCPDestination, forked_tcp.go:83). Upstream applies NAT
		// itself once the datagram is allowed through.
		if filter != nil && !udpDestinationAllowed(id.LocalAddress, id.LocalPort, filter) {
			blocked.note(id.LocalAddress, id.LocalPort)
			// Consumed: a silent drop. Returning false would make gVisor
			// emit ICMP port-unreachable, handing the guest a probe oracle.
			return true
		}
		// The pinned UDP forwarder retains the request independently of its endpoint.
		handled := upstream.HandlePacket(id, pkt)
		pkt.DecRef()
		return handled
	}
}

// udpDestinationAllowed applies the same link-local and broadcast guards as
// upstream (forwarder/udp.go:21) and then the allowlist.
//
// Hostname rules cannot be evaluated here — UDP carries no SNI or Host header
// to peek at — so an allowlist holding only hostnames denies all UDP egress.
// A guest must not be able to sidestep a hostname rule by addressing an
// allowed name's current IP directly.
func udpDestinationAllowed(dest tcpip.Address, port uint16, filter *AllowNetFilter) bool {
	// Link-local stays denied even when ec2MetadataAccess is on: IMDS speaks
	// HTTP over TCP, so opening UDP to 169.254.0.0/16 would only add egress.
	if linkLocalSubnet.Contains(dest) || dest == header.IPv4Broadcast {
		return false
	}
	ip := net.IP(dest.AsSlice())
	return !filter.requiresName(port) && !filter.deniesAddress(ip, port) && filter.admitsAddress(ip, port)
}

// maxLoggedDestinations bounds the distinct destinations that earn their own
// log line. Chosen to cover a realistic misconfiguration (a handful of
// endpoints) without letting a port scan size the map.
const maxLoggedDestinations = 256

type udpDestination struct {
	addr tcpip.Address
	port uint16
}

// blockedDestinationLog keeps drop logging bounded. UDP is connectionless and
// a guest can emit thousands of denied datagrams per second, so logging every
// drop the way the TCP path logs every blocked connection would let the guest
// flood the log. Output is capped at one line per distinct destination plus
// one per order-of-magnitude of total drops.
type blockedDestinationLog struct {
	mu            sync.Mutex
	logger        *logrus.Logger
	seen          map[udpDestination]bool
	dropped       uint64
	nextMilestone uint64
}

func newBlockedDestinationLog() *blockedDestinationLog {
	return &blockedDestinationLog{
		logger:        logrus.StandardLogger(),
		seen:          make(map[udpDestination]bool),
		nextMilestone: 1,
	}
}

func (b *blockedDestinationLog) note(addr tcpip.Address, port uint16) {
	b.mu.Lock()
	defer b.mu.Unlock()

	b.dropped++

	key := udpDestination{addr: addr, port: port}
	newDestination := !b.seen[key] && len(b.seen) < maxLoggedDestinations
	if newDestination {
		b.seen[key] = true
	}

	milestone := b.dropped >= b.nextMilestone
	if milestone {
		b.nextMilestone *= 10
	}

	if !newDestination && !milestone {
		return
	}

	b.logger.WithFields(logrus.Fields{
		"dst_ip":        addr,
		"dst_port":      port,
		"dropped_total": b.dropped,
	}).Info("allowNet UDP: blocked (no matching rule)")
}
