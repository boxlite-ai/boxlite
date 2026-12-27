package main

import (
	"context"
	"fmt"
	"net"
	"sync"
	"time"
)

const udpCutoverTimeout = 5 * time.Second

// installManagedNetwork runs before guest attachment. Only invoke it when the
// guest-link writer supports packet owners all the way to the Unix socket.
func (p *outboundPolicyController) installManagedNetwork(ctx context.Context, work *dnsLookupWork, route *proxyDNSResolver, gate *recoveryGateID) (*gatewayDNS, error) {
	var initial *recoveryGate
	if gate != nil {
		initial = &recoveryGate{recoveryGateID: *gate, Closed: true}
	} else {
		// Even an already admitted boot needs an identity for later unbinds.
		generation, err := newProxyID()
		if err != nil {
			return nil, err
		}
		initial = &recoveryGate{recoveryGateID: recoveryGateID{Generation: generation}}
		if route != nil && route.binding != nil {
			initial.Epoch = route.binding.Epoch
		} else {
			initial.Epoch, err = newProxyID()
			if err != nil {
				return nil, err
			}
		}
	}
	gateway, err := p.installGatewayDNS(ctx, work)
	if err != nil {
		return nil, err
	}
	nat := natTable(p.config)
	var natLock sync.Mutex
	p.newUDPRelay = func(snapshot *outboundSnapshot) *managedUDP {
		if snapshot.ingressClosed() {
			return nil
		}
		if snapshot.proxyDNS != nil {
			if snapshot.proxyUDP == nil || snapshot.proxyUDP.Phase != "open" {
				return nil
			}
			connect := func(ctx context.Context, target egressTarget) (net.Conn, error) {
				if target.ConnectionIP.IsLoopback() {
					return nil, proxyHandshakeFailed
				}
				return snapshot.dialer.dialTarget(ctx, "udp", target)
			}
			return newManagedUDP(ctx, p.stack, nat, &natLock, connect, maxProxyDatagram)
		}
		direct := func(ctx context.Context, target egressTarget) (net.Conn, error) {
			return snapshot.dialer.dialTarget(ctx, "udp", target)
		}
		return newManagedUDP(ctx, p.stack, nat, &natLock, direct, 0)
	}
	p.managedContext = ctx
	snapshot := *p.active.Load()
	snapshot.managed = true
	snapshot.attempt = initial.Generation
	snapshot.recoveryGate = initial
	if route != nil {
		snapshot.proxyDNS = route
		snapshot.configureResolution(work)
	}
	if err := snapshot.prepareProxyUDP(); err != nil {
		gateway.server.close()
		return nil, err
	}
	snapshot.udpRelay = p.newUDPRelay(&snapshot)
	if !p.publish(&snapshot, snapshot.state) {
		if snapshot.udpRelay != nil {
			snapshot.udpRelay.seal()
		}
		gateway.server.close()
		return nil, fmt.Errorf("managed network startup canceled")
	}
	context.AfterFunc(ctx, p.stopManagedNetwork)
	return gateway, nil
}

func (p *outboundPolicyController) stopManagedNetwork() {
	p.publication.Lock()
	p.stopped = true
	stopped := *p.active.Load()
	stopped.state = "uncertain"
	stopped.blockAll = true
	p.active.Store(&stopped)
	p.publication.Unlock()
	stopped.lookups.seal()
	stopped.dnsReplies.seal()
	if stopped.proxyDNS != nil {
		stopped.proxyDNS.handshakes.seal()
	}
	if stopped.udpRelay != nil {
		stopped.udpRelay.seal()
	}
}

// waitManagedNetwork joins work after the instance stops admission and closes
// the control and guest-link sockets.
func (p *outboundPolicyController) waitManagedNetwork(gateway *gatewayDNS) {
	p.puts.Wait()
	if relay := p.active.Load().udpRelay; relay != nil {
		<-relay.generation.drained
	}
	gateway.server.close()
	p.dnsWork.waitForShutdown()
}

// replaceManagedRoute applies a complete trusted configuration under p.mu.
func (p *outboundPolicyController) replaceManagedRoute(ctx context.Context, policy outboundPolicy, attempt string, route *proxyDNSResolver) error {
	previous := p.active.Load()
	if !previous.managed {
		return fmt.Errorf("managed proxy network is unavailable")
	}
	if !validProxyID(attempt) || attempt == previous.attempt {
		return fmt.Errorf("invalid proxy attempt")
	}
	if err := policy.validate(); err != nil {
		return err
	}
	if route != nil && route.work != p.dnsWork {
		return fmt.Errorf("proxy route must use the instance's DNS lookup capacity")
	}
	candidate, err := p.compileRoute(ctx, policy, attempt, route)
	if err != nil {
		return err
	}
	return p.applyManaged(ctx, previous, candidate)
}

func (p *outboundPolicyController) applyManaged(ctx context.Context, previous, candidate *outboundSnapshot) error {
	p.nicRetry = noNICRetry
	pending := *previous
	pending.blockAll = previous.ingressClosed() || candidate.ingressClosed()
	if !p.publish(&pending, "pending") {
		return fmt.Errorf("managed network stopped")
	}
	fail := func(err error) error {
		p.publish(&pending, "uncertain")
		return err
	}
	drain, cancel := context.WithTimeout(ctx, udpCutoverTimeout)
	defer cancel()
	if previous.udpRelay != nil {
		previous.udpRelay.seal()
	}
	if err := previous.retire(drain, candidate.proxyDNS); err != nil {
		return fail(fmt.Errorf("retire previous route: %w", err))
	}
	if previous.udpRelay != nil {
		err := previous.udpRelay.generation.wait(drain)
		if err != nil {
			return fail(fmt.Errorf("drain old UDP generation: %w", err))
		}
	}
	if err := ctx.Err(); err != nil {
		return fail(err)
	}
	// Only ordinary PUT preserves the attempt. A failed bind can still
	// have an unbound predecessor, but it needs explicit reconciliation.
	failNIC := func(err error) error {
		if ctx.Err() == nil && previous.proxyDNS == nil && candidate.proxyDNS == nil && previous.attempt == candidate.attempt {
			p.nicRetry = nicFailureRetry(previous.policy, candidate.policy)
		}
		return fail(err)
	}
	enabled := candidate.policy.Mode != "disabled"
	if !enabled {
		if err := p.nicOps.DisableNIC(p.nic); err != nil {
			return failNIC(fmt.Errorf("suspend guest NIC: %s", err))
		}
	} else if pending.blockAll || !p.stack.CheckNIC(p.nic) {
		if err := p.nicOps.EnableNIC(p.nic); err != nil {
			return failNIC(fmt.Errorf("enable guest NIC: %s", err))
		}
	}
	if p.stack.CheckNIC(p.nic) != enabled {
		return failNIC(fmt.Errorf("guest NIC did not reach requested state"))
	}
	if err := ctx.Err(); err != nil {
		return fail(err)
	}
	candidate.udpRelay = p.newUDPRelay(candidate)
	if !p.publish(candidate, "confirmed") {
		if candidate.udpRelay != nil {
			candidate.udpRelay.seal()
		}
		return fmt.Errorf("managed network stopped before confirmation")
	}
	return nil
}
