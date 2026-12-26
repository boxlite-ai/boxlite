// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

package main

// Service wiring adapted from gvisor-tap-vsock v0.8.7, pkg/virtualnetwork/services.go.
// Bind every endpoint before starting workers. Failure then only needs to close
// the endpoints already acquired, even when a later service cannot bind.

import (
	"context"
	"errors"
	"fmt"
	"net"
	"net/http"
	"slices"
	"sync"

	"github.com/containers/gvisor-tap-vsock/pkg/services/dhcp"
	"github.com/containers/gvisor-tap-vsock/pkg/tap"
	"github.com/containers/gvisor-tap-vsock/pkg/types"
	"github.com/insomniacslk/dhcp/dhcpv4"
	"github.com/miekg/dns"
	log "github.com/sirupsen/logrus"
	"gvisor.dev/gvisor/pkg/tcpip"
	"gvisor.dev/gvisor/pkg/tcpip/adapters/gonet"
	"gvisor.dev/gvisor/pkg/tcpip/network/ipv4"
	"gvisor.dev/gvisor/pkg/tcpip/stack"
)

type networkServices struct {
	tasks networkTasks
	once  sync.Once
	err   error

	leases  *dhcp.Server
	udp     net.PacketConn
	tcp     net.Listener
	zones   []types.Zone
	zonesMu sync.RWMutex
}

func newNetworkServices(config *types.Configuration, s *stack.Stack, pool *tap.IPPool) (*networkServices, error) {
	ip := net.ParseIP(config.GatewayIP).To4()
	if ip == nil {
		return nil, fmt.Errorf("invalid gateway IPv4 address %q", config.GatewayIP)
	}
	addr := tcpip.FullAddress{NIC: 1, Addr: tcpip.AddrFrom4Slice(ip), Port: 53}
	packet, err := gonet.DialUDP(s, &addr, nil, ipv4.ProtocolNumber)
	if err != nil {
		return nil, err
	}
	listener, err := gonet.ListenTCP(s, addr, ipv4.ProtocolNumber)
	if err != nil {
		return nil, errors.Join(err, packet.Close())
	}
	leases, err := dhcp.New(config, s, pool)
	if err != nil {
		return nil, errors.Join(err, listener.Close(), packet.Close())
	}

	n := &networkServices{leases: leases, udp: packet, tcp: listener, zones: slices.Clone(config.DNS)}
	n.tasks = newNetworkTasks(context.Background())
	// server4 dispatches replies in separate goroutines. Join every reply
	// admitted before cancellation and reject any late dispatch.
	reply := leases.Underlying.Handler
	leases.Underlying.Handler = func(c net.PacketConn, peer net.Addr, msg *dhcpv4.DHCPv4) {
		if !n.tasks.enter() {
			return
		}
		defer n.tasks.workers.Done()
		reply(c, peer, msg)
	}
	n.start("DHCP", leases.Serve)
	n.start("DNS UDP", func() error {
		return n.serveDNS(&dns.Server{PacketConn: packet}, dns.MinMsgSize)
	})
	n.start("DNS TCP", func() error {
		return n.serveDNS(&dns.Server{Listener: dnsListener{listener, n.tasks.ctx}}, dns.MaxMsgSize)
	})
	return n, nil
}

func (n *networkServices) start(name string, serve func() error) {
	n.tasks.workers.Go(func() {
		if err := serve(); err != nil && n.tasks.ctx.Err() == nil {
			log.WithError(err).Errorf("gvproxy %s stopped", name)
		}
	})
}

func (n *networkServices) DHCP() http.Handler { return n.leases.Mux() }

func (n *networkServices) Close() error {
	n.once.Do(func() {
		n.tasks.stop()
		n.err = errors.Join(n.leases.Underlying.Close(), n.udp.Close(), n.tcp.Close())
		n.tasks.workers.Wait()
	})
	return n.err
}

// Closing a listener leaves accepted connections alive. Interrupt both reads
// and writes so an idle DNS client cannot hold the server's final wait.
type dnsListener struct {
	net.Listener
	ctx context.Context
}

func (l dnsListener) Accept() (net.Conn, error) {
	conn, err := l.Listener.Accept()
	if err != nil {
		return nil, err
	}
	return closeOnCancel(l.ctx, conn), nil
}
