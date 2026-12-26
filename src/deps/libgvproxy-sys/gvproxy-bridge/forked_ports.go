// SPDX-License-Identifier: Apache-2.0
// Adapted from gvisor-tap-vsock v0.8.7 pkg/services/forwarder/ports.go.

package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"net/http"
	"net/netip"
	"net/url"
	"sort"
	"sync"
	"syscall"
	"time"

	"github.com/containers/gvisor-tap-vsock/pkg/sshclient"
	"github.com/containers/gvisor-tap-vsock/pkg/types"
	"gvisor.dev/gvisor/pkg/tcpip"
	"gvisor.dev/gvisor/pkg/tcpip/adapters/gonet"
	"gvisor.dev/gvisor/pkg/tcpip/network/ipv4"
	"gvisor.dev/gvisor/pkg/tcpip/stack"
)

// Each network has its own publication table. Only control operations take
// mu. Workers can finish while Unexpose or Close holds the name for cleanup.
type portForwarder struct {
	stack  *stack.Stack
	ctx    context.Context
	cancel context.CancelFunc
	mu     sync.Mutex
	ports  map[types.UnexposeRequest]publishedPort
	err    error
}

type publishedPort struct {
	types.ExposeRequest
	stop func() error
}

func newPortForwarder(s *stack.Stack) *portForwarder {
	ctx, cancel := context.WithCancel(context.Background())
	return &portForwarder{stack: s, ctx: ctx, cancel: cancel, ports: make(map[types.UnexposeRequest]publishedPort)}
}

func (f *portForwarder) Expose(protocol types.TransportProtocol, local, remote string) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.ctx.Err() != nil {
		return net.ErrClosed
	}
	key := types.UnexposeRequest{Protocol: protocol, Local: local}
	if _, ok := f.ports[key]; ok {
		return errors.New("proxy already running")
	}
	req := types.ExposeRequest{Protocol: protocol, Local: local, Remote: remote}
	ctx, cancel := context.WithCancel(f.ctx)
	var wait func() error
	var err error
	switch protocol {
	case types.UDP:
		wait, err = f.publishUDP(ctx, local, remote)
	case types.TCP, types.UNIX, types.NPIPE:
		wait, err = f.publishStream(ctx, req)
	default:
		err = fmt.Errorf("unknown protocol %s", protocol)
	}
	if err != nil {
		cancel()
		return err
	}
	if err := ctx.Err(); err != nil {
		cancel()
		return errors.Join(err, wait())
	}
	f.ports[key] = publishedPort{req, func() error {
		cancel()
		return wait()
	}}
	return nil
}

func (f *portForwarder) Unexpose(protocol types.TransportProtocol, local string) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	key := types.UnexposeRequest{Protocol: protocol, Local: local}
	p, ok := f.ports[key]
	if !ok {
		return errors.New("proxy not found")
	}
	delete(f.ports, key)
	return p.stop()
}

func (f *portForwarder) Close() error {
	f.cancel()
	f.mu.Lock()
	defer f.mu.Unlock()
	for _, p := range f.ports {
		f.err = errors.Join(f.err, p.stop())
	}
	f.ports = nil
	return f.err
}

func (f *portForwarder) Mux() http.Handler {
	mux := http.NewServeMux()
	mux.HandleFunc("/all", func(w http.ResponseWriter, _ *http.Request) {
		f.mu.Lock()
		all := make([]types.ExposeRequest, 0, len(f.ports))
		for _, p := range f.ports {
			all = append(all, p.ExposeRequest)
		}
		f.mu.Unlock()
		sort.Slice(all, func(i, j int) bool {
			if all[i].Local == all[j].Local {
				return all[i].Protocol < all[j].Protocol
			}
			return all[i].Local < all[j].Local
		})
		_ = json.NewEncoder(w).Encode(all)
	})
	mux.HandleFunc("/expose", f.update)
	mux.HandleFunc("/unexpose", f.update)
	return mux
}

func (f *portForwarder) update(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodPost {
		http.Error(w, "post only", http.StatusBadRequest)
		return
	}
	var req types.ExposeRequest
	if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
		http.Error(w, err.Error(), http.StatusBadRequest)
		return
	}
	if req.Protocol == "" {
		req.Protocol = types.TCP
	}
	var err error
	if r.URL.Path == "/unexpose" {
		err = f.Unexpose(req.Protocol, req.Local)
	} else {
		if req.Protocol != types.UNIX && req.Protocol != types.NPIPE {
			host, port, parseErr := net.SplitHostPort(req.Remote)
			if parseErr == nil && host == "" {
				host, _, parseErr = net.SplitHostPort(r.RemoteAddr)
				req.Remote = net.JoinHostPort(host, port)
			}
			if parseErr != nil {
				http.Error(w, parseErr.Error(), http.StatusBadRequest)
				return
			}
		}
		err = f.Expose(req.Protocol, req.Local, req.Remote)
	}
	if err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
	}
}

func guestPort(addr string) (tcpip.FullAddress, error) {
	ap, err := netip.ParseAddrPort(addr)
	if err != nil || !ap.Addr().Unmap().Is4() {
		return tcpip.FullAddress{}, errors.New("invalid remote addr")
	}
	return tcpip.FullAddress{NIC: 1, Addr: tcpip.AddrFrom4(ap.Addr().As4()), Port: ap.Port()}, nil
}

func (f *portForwarder) publishUDP(ctx context.Context, local, remote string) (func() error, error) {
	addr, err := guestPort(remote)
	if err != nil {
		return nil, err
	}
	listener, err := (&net.ListenConfig{}).ListenPacket(ctx, "udp", local)
	if err != nil {
		return nil, err
	}
	done := make(chan error, 1)
	go func() {
		done <- proxyUDP(ctx, listener, false, func() (net.Conn, error) {
			return gonet.DialUDP(f.stack, nil, &addr, ipv4.ProtocolNumber)
		})
	}()
	return func() error { return <-done }, nil
}

func (f *portForwarder) publishStream(ctx context.Context, req types.ExposeRequest) (func() error, error) {
	target, err := f.streamTarget(req)
	if err != nil {
		return nil, err
	}
	var listener net.Listener
	var socket boundSocket
	switch req.Protocol {
	case types.UNIX:
		if err := socket.bind(req.Local, false); err != nil {
			return nil, err
		}
		listener = socket.listener
	case types.NPIPE:
		uri, err := url.Parse(req.Local)
		if err != nil {
			return nil, err
		}
		listener, err = sshclient.ListenNpipe(uri)
		if err != nil {
			return nil, err
		}
	default:
		listener, err = (&net.ListenConfig{}).Listen(ctx, "tcp", req.Local)
		if err != nil {
			return nil, err
		}
	}

	var workers sync.WaitGroup
	workers.Go(func() {
		for ctx.Err() == nil {
			client, err := listener.Accept()
			if errors.Is(err, syscall.EMFILE) || errors.Is(err, syscall.ENFILE) {
				select {
				case <-ctx.Done():
					return
				case <-time.After(100 * time.Millisecond):
					continue
				}
			}
			if err != nil {
				return
			}
			workers.Go(func() {
				dialCtx, cancel := context.WithTimeout(ctx, 10*time.Second)
				guest, err := target.dial(dialCtx)
				cancel()
				if err != nil {
					_ = client.Close()
					return
				}
				relay(ctx, client, guest)
			})
		}
	})
	return func() error {
		err := listener.Close()
		target.interrupt()
		workers.Wait()
		if target.client != nil {
			target.client.Close()
		}
		return errors.Join(err, socket.unlink())
	}, nil
}
