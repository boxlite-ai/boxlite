package main

import (
	"bytes"
	"context"
	"encoding/binary"
	"errors"
	"io"
	"net"
	"net/http"
	"sync"
	"testing"
	"time"

	"github.com/containers/gvisor-tap-vsock/pkg/tap"
	"github.com/containers/gvisor-tap-vsock/pkg/types"
	"gvisor.dev/gvisor/pkg/tcpip"
	"gvisor.dev/gvisor/pkg/tcpip/header"
	"gvisor.dev/gvisor/pkg/tcpip/network/arp"
	"gvisor.dev/gvisor/pkg/tcpip/network/ipv4"
	"gvisor.dev/gvisor/pkg/tcpip/network/ipv6"
	"gvisor.dev/gvisor/pkg/tcpip/stack"
	"gvisor.dev/gvisor/pkg/tcpip/transport/udp"
	"gvisor.dev/gvisor/pkg/waiter"
)

type observedGuestLink struct {
	*shapedConn
	owners chan tcpip.PacketOwner
}

func (l observedGuestLink) WriteOwned(frame []byte, owner tcpip.PacketOwner, admit func() bool, probe func(context.Context) bool) (int, error) {
	n, err := l.shapedConn.WriteOwned(frame, owner, admit, probe)
	l.owners <- owner
	return n, err
}

type firstFragmentWrite struct {
	net.Conn
	once    sync.Once
	entered chan struct{}
}

func (c *firstFragmentWrite) Write(frame []byte) (int, error) {
	c.once.Do(func() { close(c.entered) })
	return c.Conn.Write(frame)
}

func TestManagedLinkFragmentsKeepOwnerThroughRealTap(t *testing.T) {
	for _, family := range []string{"IPv4", "IPv6"} {
		t.Run(family+"/direct", func(t *testing.T) { checkFragmentSeal(t, family, false) })
		t.Run(family+"/shaped", func(t *testing.T) { checkFragmentSeal(t, family, true) })
	}
}

func checkFragmentSeal(t *testing.T, family string, paced bool) {
	const mtu = 1280
	cfg := testGvproxyConfig()
	gateway := tcpip.AddrFromSlice(net.ParseIP("fd00::1").To16())
	guest := tcpip.AddrFromSlice(net.ParseIP("fd00::2").To16())
	protocol, factory, prefix := ipv6.ProtocolNumber, ipv6.NewProtocol, 64
	if family == "IPv4" {
		protocol, factory, prefix = ipv4.ProtocolNumber, ipv4.NewProtocol, 24
		gateway = tcpip.AddrFromSlice(net.ParseIP("192.0.2.1").To4())
		guest = tcpip.AddrFromSlice(net.ParseIP("192.0.2.2").To4())
	}
	link, err := tap.NewLinkEndpoint(false, mtu, cfg.GatewayMac, gateway.String(), nil)
	if err != nil {
		t.Fatal(err)
	}
	switcher := tap.NewSwitch(false, mtu)
	link.Connect(switcher)
	switcher.Connect(link)
	protocols := []stack.NetworkProtocolFactory{factory}
	if protocol == ipv4.ProtocolNumber {
		protocols = append(protocols, arp.NewProtocol)
	}
	s := stack.New(stack.Options{
		NetworkProtocols:   protocols,
		TransportProtocols: []stack.TransportProtocolFactory{udp.NewProtocol},
	})
	// The switch reader must exit before Wait detaches its link endpoint.
	t.Cleanup(func() { s.Close(); s.Wait() })
	if err := s.CreateNIC(1, link); err != nil {
		t.Fatal(err)
	}
	address := tcpip.AddressWithPrefix{Address: gateway, PrefixLen: prefix}
	if err := s.AddProtocolAddress(1, tcpip.ProtocolAddress{Protocol: protocol, AddressWithPrefix: address}, stack.AddressProperties{}); err != nil {
		t.Fatal(err)
	}
	s.SetRouteTable([]tcpip.Route{{Destination: address.Subnet(), NIC: 1}})
	guestMAC := mac(t, cfg.GuestMac)
	if err := s.AddStaticNeighbor(1, protocol, guest, guestMAC); err != nil {
		t.Fatal(err)
	}
	peer, linkSocket := net.Pipe()
	defer peer.Close()
	defer linkSocket.Close()
	ctx, cancel := context.WithTimeout(t.Context(), forwardWindow)
	defer cancel()
	entered := make(chan struct{})
	owners := make(chan tcpip.PacketOwner, 8)
	limits := &RateLimitConfig{}
	if paced {
		limits.RX = bucketCfg(65536, 100)
	}
	shaped := newShapedConn(&firstFragmentWrite{Conn: linkSocket, entered: entered}, 4, limits, nil)
	defer shaped.Close()
	done := make(chan struct{})
	go func() {
		defer close(done)
		_ = switcher.Accept(ctx, observedGuestLink{shapedConn: shaped, owners: owners}, types.QemuProtocol)
	}()
	t.Cleanup(func() {
		_ = peer.Close()
		<-done
	})
	_ = peer.SetDeadline(time.Now().Add(forwardWindow))
	learn := make([]byte, header.EthernetMinimumSize)
	header.Ethernet(learn).Encode(&header.EthernetFields{SrcAddr: guestMAC, DstAddr: link.LinkAddress(), Type: header.IPv4ProtocolNumber})
	if _, err := peer.Write(append(binary.BigEndian.AppendUint32(nil, uint32(len(learn))), learn...)); err != nil {
		t.Fatal(err)
	}
	ticker := time.NewTicker(time.Millisecond)
	defer ticker.Stop()
	for len(switcher.CAM()) == 0 {
		select {
		case <-ticker.C:
		case <-ctx.Done():
			t.Fatal("tap did not learn the guest address")
		}
	}
	var events waiter.Queue
	endpoint, stackErr := s.NewEndpoint(udp.ProtocolNumber, protocol, &events)
	if stackErr != nil {
		t.Fatal(stackErr)
	}
	defer endpoint.Close()
	if err := endpoint.Bind(tcpip.FullAddress{NIC: 1, Addr: gateway, Port: 443}); err != nil {
		t.Fatal(err)
	}
	generation := newUDPLinkGeneration()
	endpoint.SetOwner(generation)
	writeDone := make(chan tcpip.Error, 1)
	_ = linkSocket.SetWriteDeadline(time.Now().Add(forwardWindow))
	go func() {
		_, err := endpoint.Write(bytes.NewReader(make([]byte, 3000)), tcpip.WriteOptions{To: &tcpip.FullAddress{NIC: 1, Addr: guest, Port: 12345}})
		writeDone <- err
	}()
	checkOwners := func() {
		for range 3 {
			select {
			case owner := <-owners:
				if owner != generation {
					t.Fatal("fragment reached the tap without its UDP generation")
				}
			case <-ctx.Done():
				t.Fatal("fragment did not reach the tap writer")
			}
		}
	}
	// The pacer queues all fragments. An unpaced tap blocks in the first write.
	if paced {
		checkOwners()
	}
	select {
	case <-entered:
	case <-ctx.Done():
		t.Fatal("first fragment was never admitted to the guest link")
	}
	generation.seal()
	var length [4]byte
	if _, err := io.ReadFull(peer, length[:]); err != nil {
		t.Fatal(err)
	}
	frame := make([]byte, binary.BigEndian.Uint32(length[:]))
	if _, err := io.ReadFull(peer, frame); err != nil || header.Ethernet(frame).Type() != protocol {
		t.Fatalf("first admitted frame was incomplete or had the wrong family: %v", err)
	}
	if err := <-writeDone; err != nil {
		t.Fatal(err)
	}
	if !paced {
		checkOwners()
	}
	if err := generation.wait(ctx); err != nil {
		t.Fatal(err)
	}
	_ = peer.SetReadDeadline(time.Now().Add(100 * time.Millisecond))
	var timeout net.Error
	if _, err := io.ReadFull(peer, length[:]); !errors.As(err, &timeout) || !timeout.Timeout() {
		t.Fatalf("sealed generation sent another fragment: %v", err)
	}
}

func TestManagedLinkFragmentOwnerThroughRealTap(t *testing.T) {
	route, _ := startProxyDNSFixture(t, http.NotFoundHandler())
	cfg := testGvproxyConfig()
	// 2,100 bytes of UDP payload produce three IPv4 fragments at this MTU.
	cfg.MTU = 900
	owners := make(chan tcpip.PacketOwner, 8)
	tap := startNetworkWithSeams(t, cfg, networkSeams{
		beforeAttach: func(ctx context.Context, policy *outboundPolicyController) {
			gateway, err := policy.installManagedNetwork(ctx, route.work, nil, nil)
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(gateway.server.close)
		},
		wrapGuestLink: func(conn net.Conn) net.Conn {
			link := newShapedConn(conn, 4, &RateLimitConfig{RX: bucketCfg(65536, 100)}, nil)
			return observedGuestLink{shapedConn: link, owners: owners}
		},
	})

	upstream, port := listenUDP(t)
	generation := tap.policy.active.Load().udpRelay.generation
	tap.send(t, udpFrame(t, unlistedIP, port, []byte("first managed datagram")))
	if err := upstream.SetReadDeadline(time.Now().Add(forwardWindow)); err != nil {
		t.Fatal(err)
	}
	var scratch [64]byte
	_, peer, err := upstream.ReadFrom(scratch[:])
	if err != nil {
		t.Fatal(err)
	}
	if _, err := upstream.WriteTo(bytes.Repeat([]byte{0xbb}, 2100), peer); err != nil {
		t.Fatal(err)
	}

	wait, cancel := context.WithTimeout(context.Background(), forwardWindow)
	defer cancel()
	for range 3 {
		select {
		case owner := <-owners:
			if owner != generation {
				t.Fatal("IPv4 fragment lost its UDP generation")
			}
		case <-wait.Done():
			t.Fatal("IPv4 fragment reached tap without a managed packet owner")
		}
	}
	for received := 0; received < 3; {
		select {
		case frame := <-tap.frames:
			if len(frame) < header.EthernetMinimumSize+header.IPv4MinimumSize || header.Ethernet(frame).Type() != header.IPv4ProtocolNumber {
				continue
			}
			ip := header.IPv4(frame[header.EthernetMinimumSize:])
			if ip.SourceAddress().String() == unlistedIP && (ip.More() || ip.FragmentOffset() != 0) {
				received++
			}
		case <-wait.Done():
			t.Fatal("tagged IPv4 fragments did not reach the guest link")
		}
	}
}
