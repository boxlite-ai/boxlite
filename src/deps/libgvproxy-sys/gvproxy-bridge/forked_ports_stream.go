// SPDX-License-Identifier: Apache-2.0
// Adapted from gvisor-tap-vsock v0.8.7 pkg/services/forwarder/ports.go.

package main

import (
	"context"
	"errors"
	"net"
	"net/url"
	"sync"
	"sync/atomic"
	"time"

	"github.com/containers/gvisor-tap-vsock/pkg/sshclient"
	"github.com/containers/gvisor-tap-vsock/pkg/types"
	"gvisor.dev/gvisor/pkg/tcpip"
	"gvisor.dev/gvisor/pkg/tcpip/adapters/gonet"
	"gvisor.dev/gvisor/pkg/tcpip/network/ipv4"
	"gvisor.dev/gvisor/pkg/tcpip/stack"
)

// Unix sockets and named pipes can target a guest Unix socket through SSH.
// A publication owns one reusable SSH connection, including during handshake.
type streamTarget struct {
	stack *stack.Stack
	addr  tcpip.FullAddress

	tunnel *url.URL
	mu     sync.Mutex
	client *sshclient.SSHForward
	raw    atomic.Pointer[gonet.TCPConn]
}

func (f *portForwarder) streamTarget(req types.ExposeRequest) (*streamTarget, error) {
	target := &streamTarget{stack: f.stack}
	remote := req.Remote
	if req.Protocol == types.UNIX || req.Protocol == types.NPIPE {
		u, err := url.Parse(req.Remote)
		if err != nil {
			return nil, errors.New("invalid remote URI")
		}
		switch u.Scheme {
		case "tcp":
		case "ssh-tunnel":
			if u.Query().Get("key") == "" || u.Path == "" || u.Path == "/" {
				return nil, errors.New("SSH tunnel requires a key and a guest socket path")
			}
			if u.Port() == "" {
				u.Host = net.JoinHostPort(u.Hostname(), "22")
			}
			target.tunnel = u
		default:
			return nil, errors.New("unsupported remote protocol")
		}
		remote = u.Host
	}
	addr, err := guestPort(remote)
	target.addr = addr
	return target, err
}

func (t *streamTarget) dial(ctx context.Context) (net.Conn, error) {
	if t.tunnel == nil {
		return gonet.DialContextTCP(ctx, t.stack, t.addr, ipv4.ProtocolNumber)
	}
	t.mu.Lock()
	defer t.mu.Unlock()
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if t.client == nil {
		q := t.tunnel.Query()
		client, err := sshclient.CreateSSHForwardPassphrase(ctx, &url.URL{}, t.tunnel, q.Get("key"), q.Get("passphrase"), t)
		if err != nil {
			t.interrupt()
			return nil, err
		}
		t.client = client
	}
	channel, err := t.client.Tunnel(ctx)
	if c := t.raw.Load(); c != nil {
		_ = c.SetDeadline(time.Time{})
	}
	return channel, err
}

// sshclient calls this for both initial setup and reconnect. Its handshake
// can outlive DialContextTCP, so retain the transport until shutdown.
func (t *streamTarget) DialContextTCP(ctx context.Context, _ string) (net.Conn, error) {
	t.interrupt()
	c, err := gonet.DialContextTCP(ctx, t.stack, t.addr, ipv4.ProtocolNumber)
	if err != nil {
		return nil, err
	}
	if deadline, ok := ctx.Deadline(); ok {
		_ = c.SetDeadline(deadline)
	}
	t.raw.Store(c)
	if err := ctx.Err(); err != nil {
		t.interrupt()
		return nil, err
	}
	return c, nil
}

func (t *streamTarget) interrupt() {
	if c := t.raw.Swap(nil); c != nil {
		_ = c.SetDeadline(time.Now())
		_ = c.Close()
	}
}
