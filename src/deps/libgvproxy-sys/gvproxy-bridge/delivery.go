package main

import (
	"context"
	"net"
	"net/netip"
	"sync"
	"sync/atomic"

	"gvisor.dev/gvisor/pkg/tcpip/header"
)

// Each enabled interval owns one admission check. A disable invalidates it
// before the NIC operation, including when the NIC operation fails.
type deliveryGate struct {
	mu          sync.Mutex
	generation  uint64
	current     func() bool
	checkNative func(context.Context) bool
	writing     [2]atomic.Pointer[udpAdmission]
}

func (g *deliveryGate) Capture() func() bool {
	g.mu.Lock()
	defer g.mu.Unlock()
	if g.current == nil {
		return func() bool { return false }
	}
	return g.current
}

func (g *deliveryGate) SetEnabled(enabled bool) {
	g.mu.Lock()
	defer g.mu.Unlock()
	if enabled && g.current == nil {
		g.generation++
		stamp := g.generation
		g.current = func() bool {
			g.mu.Lock()
			defer g.mu.Unlock()
			return g.current != nil && stamp == g.generation
		}
	}
	if !enabled {
		g.current = nil
	}
}

// During a synchronous gVisor UDP write, transfer the socket's original
// interval only to the corresponding response on the guest link.
type udpAdmission struct {
	src, dst netip.AddrPort
	admit    func() bool
}

func (g *deliveryGate) publish(lane int, reply udpGuestReply) func() {
	if !reply.source.IsValid() {
		return func() {}
	}
	remote, ok := reply.guest.RemoteAddr().(*net.UDPAddr)
	if !ok {
		return func() {}
	}
	g.writing[lane].Store(&udpAdmission{reply.source, remote.AddrPort(), reply.admit})
	return func() { g.writing[lane].Store(nil) }
}

func (g *deliveryGate) Frame(frame []byte, native bool) (func() bool, func(context.Context) bool) {
	var probe func(context.Context) bool
	if native {
		probe = g.checkNative
	}
	if g.writing[0].Load() == nil && g.writing[1].Load() == nil {
		return nil, probe
	}
	if len(frame) < header.EthernetMinimumSize {
		return nil, probe
	}
	eth := header.Ethernet(frame)
	payload := frame[header.EthernetMinimumSize:]
	var ip header.Network
	switch eth.Type() {
	case header.IPv4ProtocolNumber:
		h := header.IPv4(payload)
		if !h.IsValid(len(payload)) || h.FragmentOffset() != 0 {
			return nil, probe
		}
		ip = h
	case header.IPv6ProtocolNumber:
		h := header.IPv6(payload)
		if !h.IsValid(len(payload)) {
			return nil, probe
		}
		ip = h
	default:
		return nil, probe
	}
	if ip.TransportProtocol() != header.UDPProtocolNumber || len(ip.Payload()) < header.UDPMinimumSize {
		return nil, probe
	}
	udp := header.UDP(ip.Payload())
	source, destination := ip.SourceAddress(), ip.DestinationAddress()
	src, _ := netip.AddrFromSlice(source.AsSlice())
	dst, _ := netip.AddrFromSlice(destination.AsSlice())
	for i := range g.writing {
		entry := g.writing[i].Load()
		if entry != nil && entry.src == netip.AddrPortFrom(src.Unmap(), udp.SourcePort()) && entry.dst == netip.AddrPortFrom(dst.Unmap(), udp.DestinationPort()) {
			return entry.admit, probe
		}
	}
	return nil, probe
}
