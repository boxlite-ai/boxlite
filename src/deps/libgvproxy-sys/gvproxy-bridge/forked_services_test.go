package main

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"net"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/containers/gvisor-tap-vsock/pkg/tap"
	"github.com/containers/gvisor-tap-vsock/pkg/types"
	"github.com/insomniacslk/dhcp/dhcpv4"
	"github.com/miekg/dns"
	"gvisor.dev/gvisor/pkg/tcpip"
	"gvisor.dev/gvisor/pkg/tcpip/adapters/gonet"
	"gvisor.dev/gvisor/pkg/tcpip/link/loopback"
	"gvisor.dev/gvisor/pkg/tcpip/network/ipv4"
	"gvisor.dev/gvisor/pkg/tcpip/stack"
	"gvisor.dev/gvisor/pkg/tcpip/transport/tcp"
	"gvisor.dev/gvisor/pkg/tcpip/transport/udp"
)

func TestReleaseDrainsDNSAndDHCP(t *testing.T) {
	id, err := createNetwork(t.Context(), releaseConfig(t))
	if err != nil {
		t.Fatal(err)
	}
	instancesMu.RLock()
	s := instances[id].vn.stack
	instancesMu.RUnlock()
	before := len(s.RegisteredEndpoints())
	if code := destroyNetwork(id); code != 0 {
		t.Fatalf("destroy: %d", code)
	}
	if before < 3 {
		t.Fatalf("expected DNS over TCP/UDP and DHCP at startup, found %d endpoints", before)
	}
	if got := len(s.RegisteredEndpoints()); got != 0 {
		t.Fatalf("%d of %d guest service endpoints still registered after release", got, before)
	}
}

// Exercise real network services without binding privileged host ports.
func guestLoopback(t *testing.T, ip tcpip.Address) *stack.Stack {
	t.Helper()
	s := stack.New(stack.Options{
		NetworkProtocols:   []stack.NetworkProtocolFactory{ipv4.NewProtocol},
		TransportProtocols: []stack.TransportProtocolFactory{tcp.NewProtocol, udp.NewProtocol},
	})
	t.Cleanup(s.Destroy)
	if err := s.CreateNIC(1, loopback.New()); err != nil {
		t.Fatal(err)
	}
	address := tcpip.ProtocolAddress{Protocol: ipv4.ProtocolNumber, AddressWithPrefix: ip.WithPrefix()}
	if err := s.AddProtocolAddress(1, address, stack.AddressProperties{}); err != nil {
		t.Fatal(err)
	}
	s.SetRouteTable([]tcpip.Route{{Destination: emptyIPv4Subnet(), NIC: 1}})
	return s
}

func TestNetworkServicesLifecycle(t *testing.T) {
	cfg := buildTapConfig(testGvproxyConfig(), types.QemuProtocol)
	_, subnet, err := net.ParseCIDR(cfg.Subnet)
	if err != nil {
		t.Fatal(err)
	}
	pool := tap.NewIPPool(subnet)
	pool.Reserve(net.ParseIP(cfg.GatewayIP), cfg.GatewayMacAddress)
	ip := addr(t, cfg.GatewayIP)
	s := guestLoopback(t, ip)

	// A late DHCP bind failure must release both earlier DNS binds.
	busy, err := gonet.DialUDP(s, &tcpip.FullAddress{NIC: 1, Port: 67}, nil, ipv4.ProtocolNumber)
	if err != nil {
		t.Fatal(err)
	}
	if n, err := newNetworkServices(cfg, s, pool); err == nil {
		n.Close()
		t.Fatal("accepted occupied DHCP port")
	}
	busy.Close()
	n, err := newNetworkServices(cfg, s, pool)
	if err != nil {
		t.Fatal(err)
	}
	defer n.Close()
	checkDHCPOffer(t, s, ip, n)

	destination := tcpip.FullAddress{NIC: 1, Addr: ip, Port: 53}
	ctx, cancel := context.WithTimeout(t.Context(), 3*time.Second)
	defer cancel()
	conn, err := gonet.DialContextTCP(ctx, s, destination, ipv4.ProtocolNumber)
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	query := func(c net.Conn, want string) {
		t.Helper()
		msg := new(dns.Msg).SetQuestion("host.boxlite.internal.", dns.TypeA)
		reply, _, err := new(dns.Client).ExchangeWithConn(msg, &dns.Conn{Conn: c})
		if err != nil || len(reply.Answer) != 1 {
			t.Fatalf("expected DNS answer %s, got %v, %v", want, reply, err)
		}
		if a, ok := reply.Answer[0].(*dns.A); !ok || a.A.String() != want {
			t.Fatalf("expected DNS address %s, got %v", want, reply.Answer)
		}
	}
	query(conn, testGvproxyConfig().HostIP)
	update := strings.NewReader(`{"Name":"boxlite.internal.","Records":[{"Name":"host","IP":"192.0.2.1"}]}`)
	n.DNS().ServeHTTP(httptest.NewRecorder(), httptest.NewRequest("POST", "/add", update))
	query(conn, "192.0.2.1")
	packet, err := gonet.DialUDP(s, nil, &destination, ipv4.ProtocolNumber)
	if err != nil {
		t.Fatal(err)
	}
	defer packet.Close()
	query(packet, "192.0.2.1")

	// Leave the DNS connection open so a passive wait would block until idle timeout.
	done := make(chan error, 1)
	go func() { done <- n.Close() }()
	select {
	case err := <-done:
		if err != nil {
			t.Fatal(err)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("closing services blocked on idle DNS connection")
	}
	_ = conn.SetReadDeadline(time.Now().Add(time.Second))
	if _, err := conn.Read(make([]byte, 1)); !errors.Is(err, io.EOF) {
		t.Fatalf("DNS client did not see EOF on close: %v", err)
	}
}

func checkDHCPOffer(t *testing.T, s *stack.Stack, ip tcpip.Address, n *networkServices) {
	t.Helper()
	dhcp, err := gonet.DialUDP(s, nil, &tcpip.FullAddress{NIC: 1, Addr: ip, Port: 67}, ipv4.ProtocolNumber)
	if err != nil {
		t.Fatal(err)
	}
	defer dhcp.Close()
	_ = dhcp.SetDeadline(time.Now().Add(3 * time.Second))
	discover, err := dhcpv4.NewDiscovery(net.HardwareAddr{2, 3, 4, 5, 6, 7})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := dhcp.Write(discover.ToBytes()); err != nil {
		t.Fatal(err)
	}
	buf := make([]byte, 1500)
	count, err := dhcp.Read(buf)
	if err != nil {
		t.Fatal(err)
	}
	offer, err := dhcpv4.FromBytes(buf[:count])
	if err != nil || offer.MessageType() != dhcpv4.MessageTypeOffer {
		t.Fatalf("expected DHCP offer, got %v, %v", offer, err)
	}
	leases := httptest.NewRecorder()
	n.DHCP().ServeHTTP(leases, httptest.NewRequest("GET", "/leases", nil))
	var records map[string]string
	if err := json.Unmarshal(leases.Body.Bytes(), &records); err != nil || records[offer.YourIPAddr.String()] != discover.ClientHWAddr.String() {
		t.Fatalf("missing offered lease: %s", leases.Body)
	}
}
