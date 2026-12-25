// SPDX-License-Identifier: Apache-2.0
// Adapted from gvisor-tap-vsock v0.8.7 pkg/services/forwarder/udp_proxy.go
// (derived from Moby's docker-proxy and vpnkit).

package main

import (
	"context"
	"errors"
	"net"
	"net/netip"
	"sync"
	"syscall"
	"time"

	"github.com/containers/gvisor-tap-vsock/pkg/services/forwarder"
)

// A published host port serves multiple senders until unexposed. A guest
// egress endpoint serves a single flow and expires when both sides go idle.
type udpProxy struct {
	listener net.PacketConn
	expire   bool
	mu       sync.Mutex
	peers    map[netip.AddrPort]net.Conn
	workers  sync.WaitGroup
}

func proxyUDP(ctx context.Context, listener net.PacketConn, expire bool, dial func() (net.Conn, error)) error {
	p := &udpProxy{listener: listener, expire: expire, peers: make(map[netip.AddrPort]net.Conn)}
	done := make(chan struct{})
	p.workers.Go(func() {
		defer close(done)
		p.receive(dial)
	})
	select {
	case <-ctx.Done():
	case <-done:
	}

	// Seal the map before closing sockets so a racing receive cannot start
	// an untracked reply worker. A gonet writer can await a writable event.
	p.mu.Lock()
	peers := p.peers
	p.peers = nil
	p.mu.Unlock()
	_ = listener.SetDeadline(time.Now())
	err := listener.Close()
	for _, c := range peers {
		_ = c.SetDeadline(time.Now())
		_ = c.Close()
	}
	p.workers.Wait()
	_ = listener.SetReadDeadline(time.Time{})
	return err
}

func (p *udpProxy) receive(dial func() (net.Conn, error)) {
	buf := make([]byte, forwarder.UDPBufSize)
	for {
		if p.expire {
			_ = p.listener.SetReadDeadline(time.Now().Add(forwarder.UDPConnTrackTimeout))
		}
		n, from, err := p.listener.ReadFrom(buf)
		if err != nil {
			return
		}
		key := from.(*net.UDPAddr).AddrPort()
		p.mu.Lock()
		if p.peers == nil {
			p.mu.Unlock()
			return
		}
		c, ok := p.peers[key]
		if !ok {
			c, err = dial()
			if err != nil {
				p.mu.Unlock()
				continue
			}
			p.peers[key] = c
			p.workers.Go(func() { p.reply(c, from, key) })
		}
		_ = c.SetReadDeadline(time.Now().Add(forwarder.UDPConnTrackTimeout))
		p.mu.Unlock()
		_, _ = c.Write(buf[:n])
	}
}

func (p *udpProxy) reply(c net.Conn, from net.Addr, key netip.AddrPort) {
	defer func() {
		p.mu.Lock()
		delete(p.peers, key)
		p.mu.Unlock()
		_ = c.SetReadDeadline(time.Time{})
		_ = c.Close()
	}()
	buf := make([]byte, forwarder.UDPBufSize)
	for {
		n, err := c.Read(buf)
		if errors.Is(err, syscall.ECONNREFUSED) {
			continue // ICMP port unreachable does not extend the idle timeout.
		}
		if err != nil {
			return
		}
		_ = c.SetReadDeadline(time.Now().Add(forwarder.UDPConnTrackTimeout))
		if p.expire {
			_ = p.listener.SetReadDeadline(time.Now().Add(forwarder.UDPConnTrackTimeout))
		}
		if _, err := p.listener.WriteTo(buf[:n], from); err != nil {
			return
		}
	}
}
