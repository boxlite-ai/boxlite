package main

// Adapted from github.com/containers/gvisor-tap-vsock v0.8.7,
// pkg/virtualnetwork (Apache-2.0). The bridge owns each service from
// construction because the upstream constructor only returns HTTP handlers.

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"math"
	"net"
	"net/http"
	"os"
	"time"

	"github.com/containers/gvisor-tap-vsock/pkg/tap"
	"github.com/containers/gvisor-tap-vsock/pkg/types"
	"gvisor.dev/gvisor/pkg/tcpip"
	"gvisor.dev/gvisor/pkg/tcpip/adapters/gonet"
	"gvisor.dev/gvisor/pkg/tcpip/link/sniffer"
	"gvisor.dev/gvisor/pkg/tcpip/network/arp"
	"gvisor.dev/gvisor/pkg/tcpip/network/ipv4"
	"gvisor.dev/gvisor/pkg/tcpip/stack"
	"gvisor.dev/gvisor/pkg/tcpip/transport/icmp"
	"gvisor.dev/gvisor/pkg/tcpip/transport/tcp"
	"gvisor.dev/gvisor/pkg/tcpip/transport/udp"
)

type virtualNetwork struct {
	stack    *stack.Stack
	link     *tap.Switch
	pool     *tap.IPPool
	ports    *portForwarder
	services *networkServices
	filters  *filterClock
	tasks    networkTasks
	capture  *os.File
}

func newVirtualNetwork(cfg *types.Configuration) (_ *virtualNetwork, err error) {
	_, subnet, err := net.ParseCIDR(cfg.Subnet)
	if err != nil {
		return nil, fmt.Errorf("parse subnet: %w", err)
	}
	gateway := net.ParseIP(cfg.GatewayIP).To4()
	if gateway == nil || subnet.IP.To4() == nil || cfg.MTU < 0 || cfg.MTU > math.MaxUint32 {
		return nil, errors.New("invalid IPv4 gateway, subnet or MTU")
	}
	route, err := tcpip.NewSubnet(tcpip.AddrFromSlice(subnet.IP), tcpip.MaskFromBytes(subnet.Mask))
	if err != nil {
		return nil, err
	}
	link, err := tap.NewLinkEndpoint(cfg.Debug, uint32(cfg.MTU), cfg.GatewayMacAddress, cfg.GatewayIP, cfg.GatewayVirtualIPs)
	if err != nil {
		return nil, err
	}
	v := &virtualNetwork{link: tap.NewSwitch(cfg.Debug, cfg.MTU), pool: tap.NewIPPool(subnet)}
	v.tasks = newNetworkTasks(context.Background())
	v.filters = &filterClock{}
	defer func() {
		if err != nil {
			err = errors.Join(err, v.Close())
		}
	}()
	v.pool.Reserve(gateway, cfg.GatewayMacAddress)
	for ip, mac := range cfg.DHCPStaticLeases {
		v.pool.Reserve(net.ParseIP(ip), mac)
	}
	link.Connect(v.link)
	v.link.Connect(link)
	var nic stack.LinkEndpoint = link
	if cfg.CaptureFile != "" {
		// A capture may replace an earlier regular file, never a socket or
		// symlink. Exclusive creation also prevents following a new link.
		if info, statErr := os.Lstat(cfg.CaptureFile); statErr == nil && info.Mode().IsRegular() {
			if err := os.Remove(cfg.CaptureFile); err != nil {
				return nil, err
			}
		}
		v.capture, err = os.OpenFile(cfg.CaptureFile, os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0600)
		if err != nil {
			return nil, err
		}
		nic, err = sniffer.NewWithWriter(link, v.capture, math.MaxUint32)
		if err != nil {
			return nil, err
		}
	}
	v.stack = stack.New(stack.Options{
		DefaultIPTables:    v.filters.defaults,
		NetworkProtocols:   []stack.NetworkProtocolFactory{ipv4.NewProtocol, arp.NewProtocol},
		TransportProtocols: []stack.TransportProtocolFactory{tcp.NewProtocol, udp.NewProtocol, icmp.NewProtocol4},
	})
	if e := v.stack.CreateNIC(1, nic); e != nil {
		return nil, errors.New(e.String())
	}
	address := tcpip.ProtocolAddress{Protocol: ipv4.ProtocolNumber, AddressWithPrefix: tcpip.AddrFrom4Slice(gateway).WithPrefix()}
	if e := v.stack.AddProtocolAddress(1, address, stack.AddressProperties{}); e != nil {
		return nil, errors.New(e.String())
	}
	if e := v.stack.SetSpoofing(1, true); e != nil {
		return nil, errors.New(e.String())
	}
	if e := v.stack.SetPromiscuousMode(1, true); e != nil {
		return nil, errors.New(e.String())
	}
	v.stack.SetRouteTable([]tcpip.Route{{Destination: route, NIC: 1}})
	v.services, err = newNetworkServices(cfg, v.stack, v.pool)
	if err != nil {
		return nil, err
	}
	v.ports = newPortForwarder(v.stack)
	return v, nil
}

// Guest packet delivery stops before any service or transport is torn down.
func (v *virtualNetwork) Close() error {
	v.tasks.stop()
	var err error
	if v.ports != nil {
		err = v.ports.Close()
	}
	if v.services != nil {
		err = errors.Join(err, v.services.Close())
	}
	if v.stack != nil {
		v.drainTransports()
		v.filters.stop()
		v.stack.Destroy()
	}
	if v.capture != nil {
		err = errors.Join(err, v.capture.Close())
	}
	return err
}

// CreateEndpoint can register a TCP endpoint after shutdown starts, then
// block waiting for a guest ACK. Stack.Destroy only sees a snapshot. Abort
// pending handshakes until all admitted handlers return, then destroy once.
func (v *virtualNetwork) drainTransports() {
	done := make(chan struct{})
	go func() {
		v.tasks.workers.Wait()
		close(done)
	}()
	for {
		for _, endpoint := range v.stack.RegisteredEndpoints() {
			endpoint.Abort()
		}
		select {
		case <-done:
			return
		case <-time.After(20 * time.Millisecond):
		}
	}
}

func (v *virtualNetwork) DialContextTCP(ctx context.Context, addr string) (net.Conn, error) {
	target, err := guestPort(addr)
	if err != nil {
		return nil, err
	}
	return gonet.DialContextTCP(ctx, v.stack, target, ipv4.ProtocolNumber)
}

func (v *virtualNetwork) ServicesMux() *http.ServeMux {
	mux := http.NewServeMux()
	mux.Handle("/services/forwarder/", http.StripPrefix("/services/forwarder", v.ports.Mux()))
	mux.Handle("/services/dns/", http.StripPrefix("/services/dns", v.services.DNS()))
	mux.Handle("/services/dhcp/", http.StripPrefix("/services/dhcp", v.services.DHCP()))
	mux.HandleFunc("/stats", func(w http.ResponseWriter, _ *http.Request) { fmt.Fprint(w, v.statsJSON()) })
	mux.HandleFunc("/leases", func(w http.ResponseWriter, _ *http.Request) { _ = json.NewEncoder(w).Encode(v.pool.Leases()) })
	mux.HandleFunc("/cam", func(w http.ResponseWriter, _ *http.Request) { _ = json.NewEncoder(w).Encode(v.link.CAM()) })
	return mux
}

// installOutboundHandlers installs stable snapshot-aware handlers and the
// global mode gate before guest traffic starts.
func installOutboundHandlers(
	tasks *networkTasks,
	s *stack.Stack,
	config *types.Configuration,
	ec2MetadataAccess bool,
	snapshot snapshotSource,
	ca *BoxCA,
	secretMatcher *SecretHostMatcher,
) error {
	// Both protocols read this immutable translation table.
	nat, err := natTable(config)
	if err != nil {
		return err
	}

	tcpFwd := TCPWithFilter(tasks, s, nat, ec2MetadataAccess, snapshot, ca, secretMatcher)
	s.SetTransportProtocolHandler(tcp.ProtocolNumber, tcpFwd.HandlePacket)

	s.SetTransportProtocolHandler(udp.ProtocolNumber, UDPWithFilter(tasks, s, nat, snapshot))

	return installOutboundModeGate(s, snapshot)
}

// natTable rebuilds gvproxy's address translation map (same logic as upstream
// parseNATTable in services.go).
func natTable(config *types.Configuration) (map[tcpip.Address]tcpip.Address, error) {
	nat := make(map[tcpip.Address]tcpip.Address)
	for source, destination := range config.NAT {
		src, dst := net.ParseIP(source).To4(), net.ParseIP(destination).To4()
		if src == nil || dst == nil {
			return nil, errors.New("invalid IPv4 NAT mapping")
		}
		nat[tcpip.AddrFrom4Slice(src)] = tcpip.AddrFrom4Slice(dst)
	}
	return nat, nil
}
