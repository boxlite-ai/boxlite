package main

import (
	"context"
	"net"
	"net/netip"
	"sync"

	"gvisor.dev/gvisor/pkg/tcpip"
	"gvisor.dev/gvisor/pkg/tcpip/adapters/gonet"
	"gvisor.dev/gvisor/pkg/tcpip/stack"
	"gvisor.dev/gvisor/pkg/tcpip/transport/udp"
	"gvisor.dev/gvisor/pkg/waiter"
)

// managedUDP owns setup, both UDP endpoints, and the generation that follows
// replies to the guest link. The legacy forwarding path has its own lifetime.
type managedUDP struct {
	ctx        context.Context
	cancel     context.CancelFunc
	generation *udpLinkGeneration
	forwarder  *udp.Forwarder
}

func newManagedUDP(ctx context.Context, s *stack.Stack, nat map[tcpip.Address]tcpip.Address, natLock *sync.Mutex, connect connectFunc, payloadLimit int, connCtrl *connController) *managedUDP {
	ctx, cancel := context.WithCancel(ctx)
	relay := &managedUDP{
		ctx: ctx, cancel: cancel, generation: newUDPLinkGeneration(),
	}
	relay.forwarder = udp.NewForwarder(s, func(request *udp.ForwarderRequest) {
		if !relay.generation.admit() {
			return
		}
		releaseConn, ok := connCtrl.admit(connProtoUDP)
		if !ok {
			relay.generation.finish(false)
			return
		}
		var queue waiter.Queue
		endpoint, err := request.CreateEndpoint(&queue)
		if err != nil {
			releaseConn()
			relay.generation.finish(false)
			return
		}
		endpoint.SetOwner(relay.generation)
		id := request.ID()
		destination := id.LocalAddress
		natLock.Lock()
		if translated, ok := nat[destination]; ok {
			destination = translated
		}
		natLock.Unlock()
		original, originalOK := netip.AddrFromSlice(id.LocalAddress.AsSlice())
		translated, translatedOK := netip.AddrFromSlice(destination.AsSlice())
		guest := gonet.NewUDPConn(&queue, endpoint)
		if !originalOK || !translatedOK || id.LocalPort == 0 {
			_ = guest.Close()
			releaseConn()
			relay.generation.finish(false)
			return
		}
		target := egressTarget{PolicyIP: original.Unmap(), ConnectionIP: translated.Unmap(), Port: id.LocalPort, Protocol: "udp"}
		go relay.runFlow(guest, target, connect, payloadLimit, releaseConn)
	})
	return relay
}

func (r *managedUDP) handle(id stack.TransportEndpointID, packet *stack.PacketBuffer) bool {
	if r.ctx.Err() != nil || r.generation.isSealed() {
		return true
	}
	handled := r.forwarder.HandlePacket(id, packet)
	// The pinned Forwarder takes a separate request reference. CreateEndpoint
	// takes its own reference for the endpoint queue, and the request has no
	// release API. Drop only the request's reference here.
	packet.DecRef()
	return handled
}

func (r *managedUDP) seal() {
	r.generation.seal()
	r.cancel()
}

// The ordinary forwarder owns the socket and idle timeout. Route changes
// cancel its guest endpoint and wait for the last physical guest write.
func (r *managedUDP) runFlow(guest net.Conn, target egressTarget, connect connectFunc, payloadLimit int, releaseConn func()) {
	defer r.generation.finish(false)
	defer releaseConn()
	forward := nativeUDPForwarder{ctx: r.ctx}
	if payloadLimit > 0 {
		guest = limitedDatagrams{Conn: guest, limit: payloadLimit}
	}
	forward.serve(guest, target, connect)
}

type limitedDatagrams struct {
	net.Conn
	limit int
}

// Drop a packet that cannot fit in the tunnel without truncating it.
func (l limitedDatagrams) Read(b []byte) (int, error) {
	for {
		n, err := l.Conn.Read(b)
		if err != nil || n <= l.limit {
			return n, err
		}
	}
}
