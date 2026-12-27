package main

import (
	"context"
	"fmt"
	"net"
	"slices"
	"sync/atomic"

	"gvisor.dev/gvisor/pkg/tcpip/header"
	"gvisor.dev/gvisor/pkg/tcpip/stack"
)

// Published snapshots are immutable. A live flow keeps its captured filter and dialer.
type outboundSnapshot struct {
	policy       outboundPolicy
	attempt      string
	filter       *AllowNetFilter
	dialer       *egressDialer
	dnsReplies   *udpLinkGeneration
	proxyDNS     *proxyDNSResolver
	lookups      *routeWork
	udpRelay     *managedUDP
	proxyUDP     *managedProxyUDP
	blockAll     bool
	recoveryGate *recoveryGate
	state        string
}

type snapshotSource func() *outboundSnapshot

func (p *outboundPolicyController) compile(ctx context.Context, policy outboundPolicy, attempt string, route *proxyDNSResolver) (*outboundSnapshot, error) {
	previous := p.active.Load()
	policy.AllowNet = append([]string{}, policy.AllowNet...)
	// A binding-only change must not reinterpret an unmarked historical
	// allow list as today's port rules. A rules PUT supplies its own marker.
	replacing := previous != nil
	if replacing && attempt != previous.attempt && policy.DenyNet == nil && previous.policy.DenyNet == nil &&
		slices.Equal(policy.AllowNet, previous.policy.AllowNet) {
		replacing = false
	}
	filter, err := policy.filter(replacing, p.config.GatewayIP, p.guestIP)
	if err != nil {
		return nil, err
	}
	dialer, err := p.newDialer(filter)
	if err != nil {
		return nil, err
	}
	if err := p.transport.link.configure(ctx, dialer, previous, policy.Mode == "disabled"); err != nil {
		return nil, err
	}
	next := &outboundSnapshot{
		policy: policy, attempt: attempt, filter: filter, dialer: dialer,
		proxyDNS: route,
	}
	if previous != nil {
		if previous.recoveryGate != nil {
			gate := *previous.recoveryGate
			// A direct candidate cannot carry traffic until the Cloud binding
			// is cleared. Restoring the previous proxy cancels that transition.
			gate.UnbindPending = route == nil && (previous.proxyDNS != nil || gate.UnbindPending)
			next.recoveryGate = &gate
		}
		if err := next.prepareProxyUDP(); err != nil {
			return nil, err
		}
	}
	next.configureResolution(p.dnsWork)
	return next, nil
}

func (s *outboundSnapshot) ingressClosed() bool {
	gate := s.recoveryGate
	return s.blockAll || s.policy.Mode == "disabled" || (gate != nil && (s.state == "uncertain" || gate.Closed || gate.UnbindPending))
}

func (s *outboundSnapshot) configureResolution(work *dnsLookupWork) {
	if s.proxyDNS == nil && work == nil {
		return
	}
	dialer := *s.dialer
	s.lookups = new(routeWork)
	dialer.setup = s.lookups
	s.dnsReplies = newUDPLinkGeneration()
	if s.proxyDNS != nil {
		dialer.resolve = s.proxyDNS.lookupIP
		dialer.setup = &s.proxyDNS.handshakes
		dialer.connect = s.proxyDNS.connect
		dialer.tunneled = true
		dialer.diagnostic = new(atomic.Pointer[proxyFailure])
		// DoH charges instance capacity inside the proxy resolver.
		work = nil
	}
	// Each worker owns admission through its return. A family can outlive
	// the caller that already got a usable answer from its sibling.
	resolve, family, lookups := dialer.resolve, dialer.resolveFamily, s.lookups
	dialer.resolve = func(ctx context.Context, host string) ([]net.IP, error) {
		return lookups.resolve(ctx, work, host, resolve)
	}
	dialer.resolveFamily = func(ctx context.Context, network, host string) ([]net.IP, error) {
		return lookups.resolve(ctx, work, host, func(ctx context.Context, host string) ([]net.IP, error) {
			return family(ctx, network, host)
		})
	}
	s.dialer = &dialer
}

func (p *outboundPolicyController) publish(snapshot *outboundSnapshot, state string) bool {
	p.publication.Lock()
	defer p.publication.Unlock()
	if p.stopped || (p.managedContext != nil && p.managedContext.Err() != nil) {
		return false
	}
	next := *snapshot
	next.state = state
	// A managed route gates new flows itself. Keep the established TCP
	// streams and local DNS replies alive while setup work drains.
	enabled := (state == "confirmed" || (snapshot.lookups != nil && state == "pending")) && !next.ingressClosed()
	if p.transport.link != nil {
		p.transport.link.enabled.Store(enabled)
	}
	// After retirement no old lookup can write to the shared UDP socket.
	// Publish its new owner before admitting lookups on the next route.
	if state == "confirmed" && next.dnsReplies != nil {
		p.config.ManagedDNS.UDP.SetOwner(next.dnsReplies)
	}
	p.active.Store(&next)
	return true
}

// The input/forward gate precedes endpoint demultiplexing, including registered
// DNS sockets and established connections. It remains effective if DisableNIC
// fails. Enabled packets continue through the original filter-table chains.
type outboundModeTarget struct {
	snapshot snapshotSource
	next     int
}

func (t *outboundModeTarget) Action(*stack.PacketBuffer, stack.Hook, *stack.Route, stack.AddressableEndpoint) (stack.RuleVerdict, int) {
	if t.snapshot().ingressClosed() {
		return stack.RuleDrop, 0
	}
	return stack.RuleJump, t.next
}

func installOutboundModeGate(s *stack.Stack, snapshot snapshotSource) error {
	tables := s.IPTables()
	for _, v6 := range []bool{false, true} {
		filter, protocol := stack.EmptyFilter4(), header.IPv4ProtocolNumber
		if v6 {
			filter, protocol = stack.EmptyFilter6(), header.IPv6ProtocolNumber
		}
		table := tables.GetTable(stack.FilterID, v6)
		table.Rules = append([]stack.Rule(nil), table.Rules...)
		ruleCount := len(table.Rules)
		for _, hook := range []stack.Hook{stack.Input, stack.Forward} {
			entry := table.BuiltinChains[hook]
			if entry < 0 || entry >= ruleCount {
				return fmt.Errorf("outbound mode gate: missing filter hook %d", hook)
			}
			table.BuiltinChains[hook] = len(table.Rules)
			table.Rules = append(table.Rules, stack.Rule{
				Filter: filter, Target: &outboundModeTarget{snapshot: snapshot, next: entry},
			}, stack.Rule{
				// A returned original chain must use this hook's underflow,
				// rather than falling through into the next appended gate.
				Filter: filter, Target: &stack.ReturnTarget{NetworkProtocol: protocol},
			})
		}
		tables.ReplaceTable(stack.FilterID, table, v6)
	}
	return nil
}
