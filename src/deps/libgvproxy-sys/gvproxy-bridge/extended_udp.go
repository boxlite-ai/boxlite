package main

import (
	"context"
	"net"
	"sync"
	"time"

	"github.com/containers/gvisor-tap-vsock/pkg/services/forwarder"
	"gvisor.dev/gvisor/pkg/tcpip/adapters/gonet"
	"gvisor.dev/gvisor/pkg/tcpip/stack"
	"gvisor.dev/gvisor/pkg/tcpip/transport/udp"
	"gvisor.dev/gvisor/pkg/waiter"
)

// One connected gVisor endpoint per tuple. UDPProxy owns the socket,
// forwarding loops and idle tracking, just as it does for IPv4.
type nativeUDPForwarder struct {
	ctx context.Context
}

func (f *nativeUDPForwarder) forward(s *stack.Stack, id stack.TransportEndpointID, pkt *stack.PacketBuffer, target egressTarget, dial connectFunc, connCtrl *connController) {
	if f.ctx != nil && f.ctx.Err() != nil {
		return
	}
	udp.NewForwarder(s, func(request *udp.ForwarderRequest) {
		releaseConn, ok := connCtrl.admit(connProtoUDP)
		if !ok {
			return
		}
		var queue waiter.Queue
		endpoint, err := request.CreateEndpoint(&queue)
		if err != nil {
			releaseConn()
			return
		}
		guest := gonet.NewUDPConn(&queue, endpoint)
		go func() {
			defer releaseConn()
			f.serve(guest, target, dial)
		}()
	}).HandlePacket(id, pkt)
	// The pinned forwarder retains the request separately from the endpoint.
	pkt.DecRef()
}

func (f *nativeUDPForwarder) serve(guest net.Conn, target egressTarget, dial connectFunc) {
	ctx := f.ctx
	if ctx == nil {
		ctx = context.Background()
	}
	listener := &nativeUDPListener{guest}
	proxy, err := forwarder.NewUDPProxy(listener, func() (net.Conn, error) {
		dialCtx, cancel := context.WithTimeout(ctx, upstreamDialTimeout)
		defer cancel()
		conn, err := dial(dialCtx, target)
		if err == nil {
			err = dialCtx.Err()
			if err != nil {
				conn.Close()
			}
		}
		if err != nil {
			// UDPProxy retries on its next read while holding the flow slot.
			// Close only the endpoint here. The dial callback holds connTrackLock.
			guest.Close()
			return nil, err
		}
		bindCloudPeer(conn, guest)
		return conn, nil
	})
	if err != nil {
		guest.Close()
		return
	}
	closeProxy := sync.OnceFunc(func() { _ = proxy.Close() })
	defer closeProxy()
	stop := context.AfterFunc(ctx, closeProxy)
	defer stop()
	proxy.Run()
}

type nativeUDPListener struct{ net.Conn }

func (l *nativeUDPListener) ReadFrom(b []byte) (int, net.Addr, error) {
	if err := l.SetReadDeadline(time.Now().Add(forwarder.UDPConnTrackTimeout)); err != nil {
		return 0, nil, err
	}
	n, err := l.Read(b)
	return n, l.RemoteAddr(), err
}

func (l *nativeUDPListener) WriteTo(b []byte, _ net.Addr) (int, error) {
	if err := l.SetReadDeadline(time.Now().Add(forwarder.UDPConnTrackTimeout)); err != nil {
		return 0, err
	}
	return l.Write(b)
}
