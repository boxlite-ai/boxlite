package main

import (
	"context"
	"net"
	"net/netip"
	"sync"
	"time"

	"github.com/containers/gvisor-tap-vsock/pkg/services/forwarder"
	"github.com/containers/gvisor-tap-vsock/pkg/types"
	"gvisor.dev/gvisor/pkg/tcpip/adapters/gonet"
	"gvisor.dev/gvisor/pkg/tcpip/stack"
	"gvisor.dev/gvisor/pkg/tcpip/transport/udp"
	"gvisor.dev/gvisor/pkg/waiter"
)

const maxExtendedUDPFlows = 256
const maxQueuedUDPReplies = 32

var udpWriterScans = [2]chan struct{}{make(chan struct{}, 4), make(chan struct{}, 4)}

type udpFlowPool struct {
	delivery     types.DeliveryGate
	ctx          context.Context
	slots        chan struct{}
	setupTimeout time.Duration
	idleTimeout  time.Duration
	replyWriter  [2]sync.Once
	v4           chan udpGuestReply
	replyMu      sync.Mutex
	replies      chan udpGuestReply
}

func newUDPFlowPool(ctx context.Context, delivery types.DeliveryGate, mixed bool) *udpFlowPool {
	var v4 chan udpGuestReply
	if mixed {
		v4 = make(chan udpGuestReply, maxQueuedUDPReplies/2)
	}
	return &udpFlowPool{
		v4:  v4,
		ctx: ctx, delivery: delivery, slots: make(chan struct{}, maxExtendedUDPFlows),
		setupTimeout: 30 * time.Second, idleTimeout: forwarder.UDPConnTrackTimeout,
		replies: make(chan udpGuestReply, maxQueuedUDPReplies-cap(v4)),
	}
}

// admit registers synchronously so a later datagram joins the same endpoint.
// The slot covers setup and both relay directions until cleanup completes.
func (p *udpFlowPool) admit(s *stack.Stack, id stack.TransportEndpointID, pkt *stack.PacketBuffer,
	target egressTarget, dial connectFunc) bool {
	if p.ctx.Err() != nil {
		return false
	}
	select {
	case p.slots <- struct{}{}:
	default:
		return false
	}
	deadline := time.Now().Add(p.setupTimeout)
	fwd := udp.NewForwarder(s, func(request *udp.ForwarderRequest) {
		var queue waiter.Queue
		endpoint, err := request.CreateEndpoint(&queue)
		if err != nil {
			<-p.slots
			return
		}
		go p.relay(gonet.NewUDPConn(&queue, endpoint), target, dial, deadline)
	})
	fwd.HandlePacket(id, pkt)
	// The pinned forwarder retains a request reference without releasing it.
	// CreateEndpoint queues a separate reference for the endpoint reader.
	pkt.DecRef()
	return true
}

func (p *udpFlowPool) relay(guest net.Conn, target egressTarget, dial connectFunc, deadline time.Time) {
	defer func() { <-p.slots }()
	closeGuest := sync.OnceFunc(func() { guest.Close() })
	defer closeGuest()
	stopGuest := context.AfterFunc(p.ctx, closeGuest)
	defer stopGuest()

	setup, cancel := context.WithDeadline(p.ctx, deadline)
	defer cancel()
	// Wait for a readable datagram before opening the external socket.
	buffer := make([]byte, forwarder.UDPBufSize)
	if guest.SetReadDeadline(deadline) != nil {
		return
	}
	n, err := guest.Read(buffer)
	if err != nil || setup.Err() != nil || !time.Now().Before(deadline) {
		return
	}
	host, err := dial(setup, target)
	expired := setup.Err() != nil || !time.Now().Before(deadline)
	cancel()
	if host == nil {
		return
	}
	closeHost := sync.OnceFunc(func() { host.Close() })
	defer closeHost()
	if err != nil || expired {
		return
	}
	bindCloudPeer(host, guest)
	stopHost := context.AfterFunc(p.ctx, closeHost)
	defer stopHost()
	flow, stopFlow := context.WithCancel(p.ctx)
	closeFlow := func() {
		stopFlow()
		closeGuest()
		closeHost()
	}
	defer closeFlow()

	relay := udpDatagramRelay{guest: guest, host: host, idleTimeout: p.idleTimeout}
	if !relay.send(host, buffer[:n]) {
		return
	}
	done := make(chan struct{})
	go func() {
		defer close(done)
		p.readReplies(flow, &relay, target, closeFlow)
		closeFlow()
	}()
	copyUDPDatagrams(guest, buffer, func(datagram []byte) bool { return relay.send(host, datagram) })
	closeFlow()
	<-done
}

// Capture the network interval at the socket boundary, before checking the
// route. A disable/enable during verification revokes only that datagram.
func (p *udpFlowPool) readReplies(flow context.Context, relay *udpDatagramRelay, target egressTarget, closeFlow func()) {
	buffer := make([]byte, forwarder.UDPBufSize)
	raw := relay.host
	scoped, managed := raw.(*cloudScopedConn)
	if managed {
		raw = scoped.Conn
	}
	for {
		n, err := raw.Read(buffer)
		if err != nil {
			return
		}
		admit := p.delivery.Capture()
		if managed && scoped.check(flow) != nil {
			return
		}
		if !admit() {
			continue
		}
		reply := udpGuestReply{admit: admit, flow: flow, guest: relay.guest, host: relay.host, datagram: buffer[:n], closeFlow: closeFlow}
		if _, ok := relay.guest.(*gonet.UDPConn); ok {
			reply.source = netip.AddrPortFrom(target.PolicyIP.Unmap(), target.Port)
		}
		if !relay.refreshDeadline() || !p.queueReply(reply, target.PolicyIP.Unmap().Is4()) {
			return
		}
	}
}

type udpGuestReply struct {
	source    netip.AddrPort
	admit     func() bool
	flow      context.Context
	guest     net.Conn
	host      net.Conn
	datagram  []byte
	closeFlow func()
}

// A blocked native route check or guest write must not delay IPv4.
func (p *udpFlowPool) queueReply(reply udpGuestReply, v4 bool) bool {
	p.replyMu.Lock()
	defer p.replyMu.Unlock()
	if p.ctx.Err() != nil || reply.flow.Err() != nil {
		return false
	}
	queue, lane := p.replies, 0
	if v4 && p.v4 != nil {
		queue, lane = p.v4, 1
	}
	if !reply.admit() || len(queue) == cap(queue) {
		return true
	}
	p.replyWriter[lane].Do(func() { go p.writeGuestReplies(queue, lane) })
	reply.datagram = append([]byte(nil), reply.datagram...)
	queue <- reply
	return true
}

func (p *udpFlowPool) writeGuestReplies(queue chan udpGuestReply, lane int) {
	defer func() {
		p.replyMu.Lock()
		defer p.replyMu.Unlock()
		for len(queue) > 0 {
			<-queue
		}
	}()
	for p.ctx.Err() == nil {
		select {
		case <-p.ctx.Done():
			return
		case reply := <-queue:
			if reply.flow.Err() != nil || !reply.admit() {
				continue
			}
			if host, ok := reply.host.(*cloudScopedConn); ok && host.checkWith(reply.flow, udpWriterScans[lane]) != nil {
				reply.closeFlow()
				continue
			}
			clear := func() {}
			if gate, ok := p.delivery.(*deliveryGate); ok {
				clear = gate.publish(lane, reply)
			}
			if p.ctx.Err() != nil || reply.flow.Err() != nil || !reply.admit() {
				clear()
				continue
			}
			n, err := reply.guest.Write(reply.datagram)
			clear()
			if err != nil || n != len(reply.datagram) {
				reply.closeFlow()
			}
		}
	}
}

// One idle deadline is renewed by datagrams in either direction.
type udpDatagramRelay struct {
	guest, host net.Conn
	idleTimeout time.Duration
	mu          sync.Mutex
	deadline    time.Time
}

func copyUDPDatagrams(src net.Conn, buffer []byte, send func([]byte) bool) {
	for {
		n, err := src.Read(buffer)
		if err != nil || !send(buffer[:n]) {
			return
		}
	}
}

func (r *udpDatagramRelay) send(dst net.Conn, datagram []byte) bool {
	if !r.refreshDeadline() {
		return false
	}
	n, err := dst.Write(datagram)
	return err == nil && n == len(datagram)
}

func (r *udpDatagramRelay) refreshDeadline() bool {
	r.mu.Lock()
	defer r.mu.Unlock()
	now := time.Now()
	if !r.deadline.IsZero() && !now.Before(r.deadline) {
		return false
	}
	r.deadline = now.Add(r.idleTimeout)
	return r.guest.SetDeadline(r.deadline) == nil && r.host.SetDeadline(r.deadline) == nil
}
