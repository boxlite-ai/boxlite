package main

import (
	"bytes"
	"context"
	"encoding/binary"
	"encoding/json"
	"net"
	"net/http"
	"net/http/httptest"
	"net/netip"
	"strings"
	"sync/atomic"
	"syscall"
	"testing"
	"time"

	"gvisor.dev/gvisor/pkg/tcpip"
	"gvisor.dev/gvisor/pkg/tcpip/checksum"
	"gvisor.dev/gvisor/pkg/tcpip/header"
	"gvisor.dev/gvisor/pkg/tcpip/network/ipv6"
)

func dualConfig() GvproxyConfig {
	cfg := testGvproxyConfig()
	cfg.IPv6 = &linkLaunch{Plan: ipv6LinkPlan{"eth0", netip.MustParseAddr("fd12:3456:789a:1::2"), netip.MustParseAddr("fd12:3456:789a:1::1")}, Challenge: strings.Repeat("a", 32)}
	return cfg
}

func confirmLink(t *testing.T, tap *guestTap, proof *linkLaunch, want int) {
	t.Helper()
	b, err := json.Marshal(proof)
	if err != nil {
		t.Fatal(err)
	}
	w := httptest.NewRecorder()
	tap.policy.transport.link.ServeHTTP(w, httptest.NewRequest("POST", "/network/guest-link", bytes.NewReader(b)))
	if w.Code != want {
		t.Fatalf("link confirmation: %d %s", w.Code, w.Body)
	}
}

func TestManagedConfirmationSurvivesRouteLoss(t *testing.T) {
	cfg := dualConfig()
	tap := startNetworkWith(t, cfg)
	link := tap.policy.transport.link
	link.guard = platformGuard{cloud: true, scope: &cloudScope{Runner: "127.0.0.1/32"}}
	confirmLink(t, tap, cfg.IPv6, http.StatusNoContent)
	confirmLink(t, tap, cfg.IPv6, http.StatusConflict)
	w := httptest.NewRecorder()
	link.ServeHTTP(w, httptest.NewRequest(http.MethodGet, "/network/guest-link", nil))
	var status struct{ Confirmed bool }
	if w.Code != http.StatusOK || json.Unmarshal(w.Body.Bytes(), &status) != nil || !status.Confirmed {
		t.Fatalf("lost Guest confirmation: %d %s", w.Code, w.Body)
	}
	replacePolicy(t, tap, `{"mode":"enabled","deny_net":["2001:db8::1"]}`, http.StatusPreconditionFailed)
	replacePolicy(t, tap, `{"mode":"enabled","deny_net":["198.51.100.1"]}`, http.StatusOK)
}

func TestNativeRollbackRequiresRoute(t *testing.T) {
	cfg := dualConfig()
	tap := startNetworkWith(t, cfg)
	confirmLink(t, tap, cfg.IPv6, http.StatusNoContent)
	replacePolicy(t, tap, `{"mode":"enabled","deny_net":["2001:db8::1"]}`, http.StatusOK)
	before := tap.policy.active.Load()
	tap.policy.transport.link.guard = platformGuard{cloud: true, scope: &cloudScope{Runner: "127.0.0.1/32"}}
	replacePolicy(t, tap, `{"mode":"enabled","deny_net":[]}`, http.StatusPreconditionFailed)
	if tap.policy.active.Load() != before {
		t.Fatal("replaced policy without a restorable predecessor")
	}
	replacePolicy(t, tap, `{"mode":"disabled","deny_net":["2001:db8::1"]}`, http.StatusOK)
	if tap.policy.active.Load().policy.Mode != "disabled" || tap.policy.transport.link.ready() {
		t.Fatal("route loss prevented disabling outbound")
	}
	replacePolicy(t, tap, `{"mode":"enabled","deny_net":["2001:db8::1"]}`, http.StatusPreconditionFailed)
	replacePolicy(t, tap, `{"mode":"enabled","allow_net":["192.0.2.1"]}`, http.StatusBadRequest)
	replacePolicy(t, tap, `{"mode":"enabled","allow_net":["192.0.2.1"],"deny_net":[]}`, http.StatusOK)
	if tap.policy.active.Load().policy.Mode != "enabled" || nativeRules(tap.policy.active.Load().filter) {
		t.Fatal("failed to replace disabled policy with IPv4 rules")
	}
}

func TestNativeRuleRequiresConfirmedLink(t *testing.T) {
	const native = `{"mode":"enabled","deny_net":["[2606:4700:4700::1111]:443"]}`
	single := startNetwork(t, []string{"original.example"})
	before := single.policy.active.Load()
	replacePolicy(t, single, native, http.StatusPreconditionFailed)
	if single.policy.active.Load() != before {
		t.Fatal("incompatible update replaced active policy")
	}
	cfg := dualConfig()
	dual := startNetworkWith(t, cfg)
	other := *cfg.IPv6
	other.Challenge = strings.Repeat("b", 32)
	confirmLink(t, dual, &other, http.StatusConflict)
	replacePolicy(t, dual, native, http.StatusPreconditionFailed)
	confirmLink(t, dual, cfg.IPv6, http.StatusNoContent)
	confirmLink(t, dual, cfg.IPv6, http.StatusConflict)
	replacePolicy(t, dual, native, http.StatusOK)
	replacePolicy(t, dual, `{"mode":"disabled","deny_net":[]}`, http.StatusOK)
	if dual.policy.transport.link.ready() {
		t.Fatal("disable did not block a confirmed link")
	}
}

func linkIPv6(text string) tcpip.Address {
	return tcpip.AddrFrom16(netip.MustParseAddr(text).As16())
}

func ipv6Frame(sourceMAC, destinationMAC tcpip.LinkAddress, src, dst tcpip.Address, next tcpip.TransportProtocolNumber, body []byte) []byte {
	frame := make([]byte, header.EthernetMinimumSize+header.IPv6MinimumSize+len(body))
	header.Ethernet(frame).Encode(&header.EthernetFields{SrcAddr: sourceMAC, DstAddr: destinationMAC, Type: ipv6.ProtocolNumber})
	ip := header.IPv6(frame[header.EthernetMinimumSize:])
	ip.Encode(&header.IPv6Fields{SrcAddr: src, DstAddr: dst, HopLimit: 255, TransportProtocol: next, PayloadLength: uint16(len(body))})
	copy(ip.Payload(), body)
	return frame
}

func icmp6Frame(sourceMAC, destinationMAC tcpip.LinkAddress, src, dst tcpip.Address, message header.ICMPv6) []byte {
	message.SetChecksum(header.ICMPv6Checksum(header.ICMPv6ChecksumParams{Header: message, Src: src, Dst: dst}))
	return ipv6Frame(sourceMAC, destinationMAC, src, dst, header.ICMPv6ProtocolNumber, message)
}

func solicitation(target tcpip.Address, hardware tcpip.LinkAddress) header.ICMPv6 {
	var options header.NDPOptionsSerializer
	if hardware != "" {
		options = append(options, header.NDPSourceLinkLayerAddressOption(hardware))
	}
	message := make(header.ICMPv6, header.ICMPv6NeighborSolicitMinimumSize+options.Length())
	message.SetType(header.ICMPv6NeighborSolicit)
	body := header.NDPNeighborSolicit(message.MessageBody())
	body.SetTargetAddress(target)
	body.Options().Serialize(options)
	return message
}

func TestNativeUDPRelay(t *testing.T) {
	cfg := dualConfig()
	listener, err := net.ListenUDP("udp6", &net.UDPAddr{IP: net.IPv6loopback})
	if err != nil {
		t.Fatal(err)
	}
	defer listener.Close()
	attempts := make(chan string, 8)
	tap := startNetworkWithSeams(t, cfg, networkSeams{dial: func(ctx context.Context, network, peer string) (net.Conn, error) {
		attempts <- network + " " + peer
		return (&net.Dialer{}).DialContext(ctx, network, listener.LocalAddr().String())
	}})
	send := nativeSender(t, tap, cfg)
	send(3000)
	gateway := linkIPv6(cfg.IPv6.Plan.Gateway.String())
	group := header.SolicitedNodeAddr(gateway)
	tap.send(t, icmp6Frame(mac(t, cfg.GuestMac), header.EthernetAddressFromMulticastIPv6Address(group), header.IPv6Any, group, solicitation(gateway, "")))
	select {
	case frame := <-tap.frames:
		if header.ICMPv6(header.IPv6(frame[14:]).Payload()).Type() != header.ICMPv6NeighborAdvert {
			t.Fatal("missing neighbor advertisement")
		}
	case <-time.After(forwardWindow):
		t.Fatal("no DAD reply")
	}
	confirmLink(t, tap, cfg.IPv6, http.StatusNoContent)
	replacePolicy(t, tap, `{"mode":"enabled","deny_net":["[2606:4700:4700::1111]:443"]}`, http.StatusOK)
	send(3001)
	_ = listener.SetReadDeadline(time.Now().Add(150 * time.Millisecond))
	buf := make([]byte, 64)
	if _, _, err := listener.ReadFromUDP(buf); err == nil || len(attempts) != 0 {
		t.Fatal("unconfirmed or denied UDP dial")
	}
	replacePolicy(t, tap, `{"mode":"enabled","allow_net":["[2606:4700:4700::1111]:443"],"deny_net":[]}`, http.StatusOK)
	send(3002)
	_ = listener.SetReadDeadline(time.Now().Add(forwardWindow))
	n, peer, err := listener.ReadFromUDP(buf)
	if err != nil || !peer.AddrPort().Addr().Is6() || string(buf[:n]) != "udp" || <-attempts != "udp6 [2606:4700:4700::1111]:443" {
		t.Fatalf("native datagram %d %v %v", n, peer, err)
	}
}

func TestNativeUDPFragments(t *testing.T) {
	cfg := dualConfig()
	server, err := net.ListenUDP("udp6", &net.UDPAddr{IP: net.IPv6loopback})
	if err != nil {
		t.Fatal(err)
	}
	defer server.Close()
	tap := startNetworkWithSeams(t, cfg, networkSeams{dial: func(ctx context.Context, network, peer string) (net.Conn, error) {
		if peer != "[2606:4700:4700::1111]:443" || network != "udp6" {
			t.Errorf("unexpected fragmented dial %s %s", network, peer)
		}
		return (&net.Dialer{}).DialContext(ctx, network, server.LocalAddr().String())
	}})
	confirmLink(t, tap, cfg.IPv6, http.StatusNoContent)
	replacePolicy(t, tap, `{"mode":"enabled","allow_net":["[2606:4700:4700::1111]:443"],"deny_net":[]}`, http.StatusOK)
	dst := linkIPv6("2606:4700:4700::1111")
	const data = "fragmented datagram"
	send := func(id uint32, src tcpip.Address, port uint16, first, last bool, next byte) {
		body := make(header.UDP, header.UDPMinimumSize+len(data))
		body.Encode(&header.UDPFields{SrcPort: uint16(3000 + id), DstPort: port, Length: uint16(len(body))})
		copy(body.Payload(), data)
		pseudo := header.PseudoHeaderChecksum(header.UDPProtocolNumber, src, dst, uint16(len(body)))
		body.SetChecksum(^body.CalculateChecksum(checksum.Checksum(body.Payload(), pseudo)))
		fragment := func(offset uint16, payload []byte) {
			f := make([]byte, header.IPv6FragmentHeaderSize+len(payload))
			f[0] = next
			binary.BigEndian.PutUint16(f[2:], offset)
			binary.BigEndian.PutUint32(f[4:], id)
			copy(f[8:], payload)
			tap.send(t, ipv6Frame(mac(t, cfg.GuestMac), mac(t, cfg.GatewayMac), src, dst, header.IPv6FragmentHeader, f))
		}
		if last {
			fragment(16, body[16:])
		}
		if first {
			fragment(1, body[:16])
		}
	}
	src := linkIPv6(cfg.IPv6.Plan.Guest.String())
	const udp = byte(header.UDPProtocolNumber)
	send(1, src, 444, true, true, udp)
	send(2, linkIPv6("fd12:3456:789a:1::3"), 443, true, true, udp)
	send(3, src, 443, true, false, udp)
	send(4, src, 443, false, true, udp)
	send(5, src, 443, true, true, header.IPv6FragmentHeader)
	buf := make([]byte, 64)
	quiet := func() {
		t.Helper()
		_ = server.SetReadDeadline(time.Now().Add(150 * time.Millisecond))
		if _, _, err := server.ReadFromUDP(buf); err == nil {
			t.Fatal("unexpected delivery")
		}
	}
	quiet()
	send(6, src, 443, true, true, udp)
	_ = server.SetReadDeadline(time.Now().Add(forwardWindow))
	n, _, err := server.ReadFromUDP(buf)
	if err != nil || string(buf[:n]) != data {
		t.Fatalf("out-of-order UDP reassembly: %q %v", buf[:n], err)
	}
	quiet()
}

func nativeSender(t *testing.T, tap *guestTap, cfg GvproxyConfig) func(uint16) {
	dst := linkIPv6("2606:4700:4700::1111")
	src := linkIPv6(cfg.IPv6.Plan.Guest.String())
	return func(port uint16) {
		body := make(header.UDP, header.UDPMinimumSize+3)
		body.Encode(&header.UDPFields{SrcPort: port, DstPort: 443, Length: uint16(len(body))})
		copy(body.Payload(), "udp")
		pseudo := header.PseudoHeaderChecksum(header.UDPProtocolNumber, src, dst, uint16(len(body)))
		body.SetChecksum(^body.CalculateChecksum(checksum.Checksum(body.Payload(), pseudo)))
		tap.send(t, ipv6Frame(mac(t, cfg.GuestMac), mac(t, cfg.GatewayMac), src, dst, header.UDPProtocolNumber, body))
	}

}

func TestNativeAndMappedDial(t *testing.T) {
	for _, tc := range []struct{ ip, network, local string }{
		{"::ffff:192.0.2.1", "tcp4", "127.0.0.1:0"},
		{"2606:4700:4700::1111", "tcp6", "[::1]:0"},
	} {
		t.Run(tc.network, func(t *testing.T) {
			listener, err := net.Listen(tc.network, tc.local)
			if err != nil {
				t.Fatal(err)
			}
			defer listener.Close()
			ip := netip.MustParseAddr(tc.ip)
			target := egressTarget{PolicyIP: ip, ConnectionIP: ip, Port: 443}
			calls := 0
			d := egressDialer{nativeReady: func() bool { return true }, dial: func(ctx context.Context, network, peer string) (net.Conn, error) {
				calls++
				if netip.MustParseAddrPort(peer).Addr() != ip.Unmap() || network != tc.network {
					t.Fatalf("dial %s %s", network, peer)
				}
				return (&net.Dialer{}).DialContext(ctx, network, listener.Addr().String())
			}}

			conn, err := d.byAddress(target)(t.Context())
			if err != nil {
				t.Fatal(err)
			}
			defer conn.Close()
			peer, err := listener.Accept()
			if err != nil {
				t.Fatal(err)
			}
			defer peer.Close()
			_ = peer.SetDeadline(time.Now().Add(forwardWindow))
			if _, err = conn.Write([]byte("x")); err != nil {
				t.Fatal(err)
			}
			var buf [1]byte
			if _, err = peer.Read(buf[:]); err != nil || buf[0] != 'x' || peer.RemoteAddr().(*net.TCPAddr).AddrPort().Addr().Is6() != ip.Unmap().Is6() {
				t.Fatal("wrong peer or payload", err)
			}
		})
	}
}

func TestNativeUDPReplyAfterReenable(t *testing.T) {
	for _, disable := range []bool{true, false} {
		name, want := "enabled", "BC"
		if disable {
			name = "reenabled"
		}
		t.Run(name, func(t *testing.T) {
			cfg := dualConfig()
			listener, err := net.ListenUDP("udp6", &net.UDPAddr{IP: net.IPv6loopback})
			if err != nil {
				t.Fatal(err)
			}
			defer listener.Close()
			stalled, resume := make(chan struct{}), make(chan struct{})
			var checks atomic.Int32
			tap := startNetworkWithSeams(t, cfg, networkSeams{dial: func(ctx context.Context, network, _ string) (net.Conn, error) {
				conn, err := (&net.Dialer{}).DialContext(ctx, network, listener.LocalAddr().String())
				if err != nil {
					return nil, err
				}
				return &cloudScopedConn{Conn: conn, verify: func(ctx context.Context) error {
					if checks.Add(1) == 2 {
						close(stalled)
						select {
						case <-resume:
						case <-ctx.Done():
							return ctx.Err()
						}
					}
					return nil
				}}, nil
			}})
			confirmLink(t, tap, cfg.IPv6, http.StatusNoContent)
			nativeSender(t, tap, cfg)(3100)
			_ = listener.SetReadDeadline(time.Now().Add(forwardWindow))
			_, peer, err := listener.ReadFromUDP(make([]byte, 64))
			if err != nil {
				t.Fatal(err)
			}

			if _, err := listener.WriteToUDP([]byte("B"), peer); err != nil {
				t.Fatal(err)
			}
			select {
			case <-stalled:
			case <-time.After(forwardWindow):
				t.Fatal("missing scope check")
			}
			v4, port := listenUDP(t)
			tap.send(t, udpFrame(t, unlistedIP, port, []byte("4")))
			_ = v4.SetReadDeadline(time.Now().Add(400 * time.Millisecond))
			if _, _, err := v4.ReadFrom(make([]byte, 8)); err != nil {
				t.Fatal("IPv4 stalled behind IPv6", err)
			}
			if disable {
				replacePolicy(t, tap, `{"mode":"disabled"}`, http.StatusOK)
			}
			replacePolicy(t, tap, `{"mode":"enabled","deny_net":["example.org"]}`, http.StatusOK)
			if _, err := listener.WriteToUDP([]byte("C"), peer); err != nil {
				t.Fatal(err)
			}

			// Teach the newly enabled NIC the guest's link address before release.
			gateway := linkIPv6(cfg.IPv6.Plan.Gateway.String())
			group := header.SolicitedNodeAddr(gateway)
			guest := mac(t, cfg.GuestMac)
			tap.send(t, icmp6Frame(guest, header.EthernetAddressFromMulticastIPv6Address(group), linkIPv6(cfg.IPv6.Plan.Guest.String()), group, solicitation(gateway, guest)))
			close(resume)
			got := ""
			deadline := time.After(forwardWindow)
			for !strings.HasSuffix(got, "C") {
				select {
				case frame := <-tap.frames:
					if len(frame) < header.EthernetMinimumSize+header.IPv6MinimumSize || header.Ethernet(frame).Type() != ipv6.ProtocolNumber {
						continue
					}
					packet := header.IPv6(frame[header.EthernetMinimumSize:])
					if packet.TransportProtocol() == header.UDPProtocolNumber {
						got += string(header.UDP(packet.Payload()).Payload())
					}
				case <-deadline:
					t.Fatalf("guest received %q, want %q", got, want)
				}
			}
			if got != want {
				t.Fatalf("guest received %q, want %q", got, want)
			}
		})
	}
}

func TestNativeUDPConcurrentSources(t *testing.T) {
	cfg := dualConfig()
	server, err := net.ListenUDP("udp6", &net.UDPAddr{IP: net.IPv6loopback})
	if err != nil {
		t.Fatal(err)
	}
	defer server.Close()
	tap := startNetworkWithSeams(t, cfg, networkSeams{dial: func(ctx context.Context, network, peer string) (net.Conn, error) {
		return (&net.Dialer{}).DialContext(ctx, network, server.LocalAddr().String())
	}})
	confirmLink(t, tap, cfg.IPv6, http.StatusNoContent)
	send := nativeSender(t, tap, cfg)
	buf := make([]byte, 16)
	for i := range 260 {
		send(uint16(4000 + i))
		_ = server.SetReadDeadline(time.Now().Add(forwardWindow))
		n, _, err := server.ReadFromUDP(buf)
		if err != nil || string(buf[:n]) != "udp" {
			t.Fatalf("source %d failed: %v", i+1, err)
		}
	}
}

func TestNativeRouteErrorClassification(t *testing.T) {
	cfg := dualConfig()
	tap := startNetworkWith(t, cfg)
	confirmLink(t, tap, cfg.IPv6, http.StatusNoContent)
	link := tap.policy.transport.link
	before := tap.policy.active.Load()
	const native = `{"mode":"enabled","deny_net":["2606:4700::1"]}`
	for _, tc := range []struct {
		err    error
		status int
	}{
		{syscall.ENETUNREACH, http.StatusPreconditionFailed},
		{syscall.EMFILE, http.StatusBadRequest},
		{context.DeadlineExceeded, http.StatusBadRequest},
		{context.Canceled, http.StatusBadRequest},
	} {
		link.guard.localProbe = func(context.Context) error { return tc.err }
		replacePolicy(t, tap, native, tc.status)
		if tap.policy.active.Load() != before {
			t.Fatal("rejected probe changed policy")
		}
	}
	link.guard.localProbe = func(context.Context) error { t.Error("disable tried to verify route"); return nil }
	replacePolicy(t, tap, `{"mode":"disabled","deny_net":[]}`, http.StatusOK)
}
