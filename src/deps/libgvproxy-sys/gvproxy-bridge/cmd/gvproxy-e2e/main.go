// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

// Command gvproxy-e2e runs one gvisor-tap-vsock network for the virtio-net
// snapshot/restore E2E test in boxlite-vmm: a QEMU-protocol Unix listener, a
// static guest address, and the host loopback mapped to 192.168.127.3. It
// serves one VM stream, the way gvproxy_create does, and exits when that
// stream ends.
package main

import (
	"context"
	"flag"
	"fmt"
	"net"
	"os"

	"github.com/containers/gvisor-tap-vsock/pkg/types"
	"github.com/containers/gvisor-tap-vsock/pkg/virtualnetwork"
)

func main() {
	socket := flag.String("listen", "", "Unix socket path that serves the VM stream")
	flag.Parse()
	if *socket == "" {
		fmt.Fprintln(os.Stderr, "gvproxy-e2e: -listen is required")
		os.Exit(2)
	}
	guestMAC, err := net.ParseMAC("5a:94:ef:e4:0c:ee")
	if err != nil {
		fmt.Fprintln(os.Stderr, "gvproxy-e2e:", err)
		os.Exit(1)
	}
	gatewayMAC, err := net.ParseMAC("5a:94:ef:e4:0c:dd")
	if err != nil {
		fmt.Fprintln(os.Stderr, "gvproxy-e2e:", err)
		os.Exit(1)
	}
	network, err := virtualnetwork.New(&types.Configuration{
		DHCPStaticLeases:  map[string]string{"192.168.127.2": guestMAC.String()},
		Forwards:          map[string]string{},
		GatewayIP:         "192.168.127.1",
		GatewayMacAddress: gatewayMAC.String(),
		GatewayVirtualIPs: []string{"192.168.127.1", "192.168.127.3"},
		MTU:               1500,
		NAT:               map[string]string{"192.168.127.3": "127.0.0.1"},
		Protocol:          types.QemuProtocol,
		Subnet:            "192.168.127.0/24",
	})
	if err != nil {
		fmt.Fprintln(os.Stderr, "gvproxy-e2e:", err)
		os.Exit(1)
	}
	listener, err := net.Listen("unix", *socket)
	if err != nil {
		fmt.Fprintln(os.Stderr, "gvproxy-e2e:", err)
		os.Exit(1)
	}
	conn, err := listener.Accept()
	listener.Close()
	if err != nil {
		fmt.Fprintln(os.Stderr, "gvproxy-e2e:", err)
		os.Exit(1)
	}
	if err := network.AcceptQemu(context.Background(), conn); err != nil {
		fmt.Fprintln(os.Stderr, "gvproxy-e2e:", err)
		os.Exit(1)
	}
}
