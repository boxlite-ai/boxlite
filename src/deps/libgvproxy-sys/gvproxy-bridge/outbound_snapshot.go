package main

import (
	"context"
	"fmt"

	"gvisor.dev/gvisor/pkg/tcpip/header"
	"gvisor.dev/gvisor/pkg/tcpip/stack"
)

// Published snapshots are immutable. A flow keeps its filter and dialer even
// when a replacement publishes another snapshot or changes application state.
type outboundSnapshot struct {
	policy outboundPolicy
	filter *AllowNetFilter
	dialer *egressDialer
	state  string
}

type snapshotSource func() *outboundSnapshot

func (p *outboundPolicyController) compile(ctx context.Context, policy outboundPolicy, previous *outboundSnapshot) (*outboundSnapshot, error) {
	policy.AllowNet = append([]string{}, policy.AllowNet...)
	filter, err := policy.filter(previous != nil, p.config.GatewayIP, p.guestIP)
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
	return &outboundSnapshot{policy: policy, filter: filter, dialer: dialer}, nil
}

func (p *outboundPolicyController) publish(snapshot *outboundSnapshot, state string) {
	next := *snapshot
	next.state = state
	gate := p.config.Delivery
	enabled := state == "confirmed" && snapshot.policy.Mode == "enabled"
	if gate != nil && !enabled {
		gate.SetEnabled(false)
	}
	if p.transport.link != nil {
		p.transport.link.enabled.Store(enabled)
	}
	p.active.Store(&next)
	if gate != nil && enabled {
		gate.SetEnabled(true)
	}
}

// The input/forward gate precedes endpoint demultiplexing, including registered
// DNS sockets and established connections. It remains effective if DisableNIC
// fails. Enabled packets continue through the original filter-table chains.
type outboundModeTarget struct {
	snapshot snapshotSource
	next     int
}

func (t *outboundModeTarget) Action(*stack.PacketBuffer, stack.Hook, *stack.Route, stack.AddressableEndpoint) (stack.RuleVerdict, int) {
	if t.snapshot().policy.Mode == "disabled" {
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
