package main

import (
	"context"
	"fmt"
	"net"
	"net/netip"
	"sync"
)

func (d *egressDialer) scopedDial(ctx context.Context, target egressTarget, dial func() (net.Conn, error)) (net.Conn, error) {
	if !d.guard.cloud || !target.ConnectionIP.Is6() {
		return dial()
	}
	verify := func(ctx context.Context) error {
		if target.PolicyIP != target.ConnectionIP {
			if err := d.guard.checkLiveScope(ctx, netip.AddrPortFrom(target.PolicyIP, target.Port)); err != nil {
				return err
			}
		}
		return d.guard.checkLiveScope(ctx, netip.AddrPortFrom(target.ConnectionIP, target.Port))
	}
	if err := boundedScan(ctx, deliveryScans, verify); err != nil {
		return nil, err
	}
	conn, err := dial()
	if err != nil {
		return nil, err
	}
	// A tunnel's physical peer is the registered proxy. Its own socket
	// has already passed the same checks in dialProxyPeer.
	if d.tunneled {
		return &cloudScopedConn{Conn: conn, verify: verify}, nil
	}
	peer, err := netip.ParseAddrPort(conn.RemoteAddr().String())
	if err != nil || peer.Addr().Unmap() != target.ConnectionIP || peer.Port() != target.Port {
		_ = conn.Close()
		return nil, fmt.Errorf("managed socket peer mismatch")
	}
	local, err := netip.ParseAddrPort(conn.LocalAddr().String())
	if err != nil || local.Addr() != d.guard.uplink.source {
		_ = conn.Close()
		return nil, fmt.Errorf("managed IPv6 source mismatch")
	}
	return &cloudScopedConn{Conn: conn, verify: verify}, nil
}

type cloudScopedConn struct {
	net.Conn
	verify func(context.Context) error
	peer   net.Conn
	abort  sync.Once
}

func bindCloudPeer(host, guest net.Conn) {
	if conn, ok := host.(*cloudScopedConn); ok {
		conn.peer = guest
	}
}

func (conn *cloudScopedConn) check(ctx context.Context) error {
	err := boundedScan(ctx, deliveryScans, conn.verify)
	if err != nil {
		conn.abort.Do(func() {
			_ = conn.Close()
			if conn.peer != nil {
				_ = conn.peer.Close()
			}
		})
	}
	return err
}

func (conn *cloudScopedConn) Write(data []byte) (int, error) {
	if err := conn.check(context.Background()); err != nil {
		return 0, err
	}
	return conn.Conn.Write(data)
}

func (conn *cloudScopedConn) Read(data []byte) (int, error) {
	size, err := conn.Conn.Read(data)
	if size > 0 {
		if scopeErr := conn.check(context.Background()); scopeErr != nil {
			return 0, scopeErr
		}
	}
	return size, err
}
