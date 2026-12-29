package main

// forked_tcp_inspect_test.go — what the gateway does once it has peeked a name.
//
// These tests drive the real virtual network the way udp_filter_test.go does,
// but the guest end is a second gVisor stack instead of hand-rolled frames:
// inspectAndForward performs the TCP handshake itself (CreateEndpoint) and
// then blocks reading guest data, so reaching its decision needs a real TCP
// client, not a bare SYN. gonet.DialContextTCP over a channel endpoint gives
// one, and hands back a net.Conn that tls.Client can drive.
//
// Decisions are observed through the forwarder's own log lines and through
// the dial seam, so no listener on a privileged port is needed and no packet
// leaves the process.

import (
	"bufio"
	"context"
	"crypto/tls"
	"encoding/binary"
	"errors"
	"io"
	"net"
	"net/http"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/sirupsen/logrus"
	"gvisor.dev/gvisor/pkg/buffer"
	"gvisor.dev/gvisor/pkg/tcpip"
	"gvisor.dev/gvisor/pkg/tcpip/adapters/gonet"
	"gvisor.dev/gvisor/pkg/tcpip/link/channel"
	"gvisor.dev/gvisor/pkg/tcpip/link/ethernet"
	"gvisor.dev/gvisor/pkg/tcpip/network/arp"
	"gvisor.dev/gvisor/pkg/tcpip/network/ipv4"
	"gvisor.dev/gvisor/pkg/tcpip/stack"
	"gvisor.dev/gvisor/pkg/tcpip/transport/tcp"
)

// coveringCIDR covers unlistedIP (198.51.100.9), so a destination can be
// allowed by an IP rule rather than by a hostname rule.
const coveringCIDR = "198.51.100.0/24"

// guestDialer opens a TCP connection from the guest stack to dstIP:port.
type guestDialer func(dstIP string, port uint16) (net.Conn, error)

// startGuestStack attaches a second gVisor stack to the tap as the guest, so
// tests get a real net.Conn instead of hand-built frames.
func startGuestStack(t *testing.T, tap *guestTap, cfg GvproxyConfig) guestDialer {
	t.Helper()
	s := attachGuestStack(t, tap, cfg)
	return func(dstIP string, port uint16) (net.Conn, error) {
		dialCtx, dialCancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer dialCancel()
		return gonet.DialContextTCP(dialCtx, s, tcpip.FullAddress{
			NIC:  1,
			Addr: tcpip.AddrFromSlice(net.ParseIP(dstIP).To4()),
			Port: port,
		}, ipv4.ProtocolNumber)
	}
}

func attachGuestStack(t *testing.T, tap *guestTap, cfg GvproxyConfig) *stack.Stack {
	t.Helper()

	guestMAC, err := net.ParseMAC(cfg.GuestMac)
	if err != nil {
		t.Fatalf("parse guest MAC: %v", err)
	}

	s := stack.New(stack.Options{
		NetworkProtocols:   []stack.NetworkProtocolFactory{ipv4.NewProtocol, arp.NewProtocol},
		TransportProtocols: []stack.TransportProtocolFactory{tcp.NewProtocol},
	})
	t.Cleanup(s.Close)

	ch := channel.New(512, uint32(cfg.MTU), tcpip.LinkAddress(guestMAC))
	const nicID = tcpip.NICID(1)
	if err := s.CreateNIC(nicID, ethernet.New(ch)); err != nil {
		t.Fatalf("CreateNIC: %v", err)
	}

	guestAddr := tcpip.AddrFromSlice(net.ParseIP(cfg.GuestIP).To4())
	if err := s.AddProtocolAddress(nicID, tcpip.ProtocolAddress{
		Protocol:          ipv4.ProtocolNumber,
		AddressWithPrefix: guestAddr.WithPrefix(),
	}, stack.AddressProperties{}); err != nil {
		t.Fatalf("AddProtocolAddress: %v", err)
	}
	s.SetRouteTable([]tcpip.Route{{
		Destination: emptyIPv4Subnet(),
		Gateway:     tcpip.AddrFromSlice(net.ParseIP(cfg.GatewayIP).To4()),
		NIC:         nicID,
	}})

	// guest stack → gateway: length-prefixed frames, matching wrapConn's
	// framing on the other end of the pipe.
	ctx, cancel := context.WithCancel(context.Background())
	t.Cleanup(cancel)
	go func() {
		for {
			pkt := ch.ReadContext(ctx)
			if pkt == nil {
				return
			}
			frame := pkt.ToView().AsSlice()
			pkt.DecRef()
			var size [4]byte
			binary.BigEndian.PutUint32(size[:], uint32(len(frame)))
			if _, err := tap.conn.Write(append(size[:], frame...)); err != nil {
				return
			}
		}
	}()

	// gateway → guest stack. guestTap.readLoop already owns the socket read
	// side and republishes frames on tap.frames.
	go func() {
		for {
			select {
			case <-ctx.Done():
				return
			case frame := <-tap.frames:
				ch.InjectInbound(ipv4.ProtocolNumber, stack.NewPacketBuffer(stack.PacketBufferOptions{
					Payload: buffer.MakeWithData(frame),
				}))
			}
		}
	}()

	return s
}

func emptyIPv4Subnet() tcpip.Subnet {
	subnet, err := tcpip.NewSubnet(tcpip.AddrFromSlice(net.IPv4zero.To4()), tcpip.MaskFromBytes(net.IPv4Mask(0, 0, 0, 0)))
	if err != nil {
		panic("empty IPv4 subnet: " + err.Error())
	}
	return subnet
}

// tlsHandshakeTo drives a guest TLS handshake with the given SNI. The
// handshake only completes against the MITM proxy; for a plain forward it
// fails once the peeked bytes are relayed nowhere, which is fine — the
// forwarder's decision has been logged by then.
func tlsHandshakeTo(t *testing.T, dial guestDialer, dstIP, sni string) (*tls.ConnectionState, error) {
	t.Helper()

	conn, err := dial(dstIP, 443)
	if err != nil {
		return nil, err
	}
	t.Cleanup(func() { _ = conn.Close() })

	_ = conn.SetDeadline(time.Now().Add(5 * time.Second))
	tlsConn := tls.Client(conn, &tls.Config{
		ServerName:         sni,
		InsecureSkipVerify: true, // the identity under test is the issuer, checked by callers
	})
	if err := tlsConn.Handshake(); err != nil {
		return nil, err
	}
	state := tlsConn.ConnectionState()
	return &state, nil
}

// logCapture collects logrus entries for the duration of one test. Fire runs
// on whichever gvproxy goroutine logged, so the slice needs a lock: the
// forwarder decides on a stack goroutine while the test thread reads.
type logCapture struct {
	mu      sync.Mutex
	entries []*logrus.Entry
}

func (c *logCapture) Levels() []logrus.Level { return logrus.AllLevels }
func (c *logCapture) Fire(e *logrus.Entry) error {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.entries = append(c.entries, e)
	return nil
}

// messagesFor returns the log messages recorded for one hostname field.
func (c *logCapture) messagesFor(hostname string) []string {
	c.mu.Lock()
	defer c.mu.Unlock()
	var out []string
	for _, e := range c.entries {
		if got, ok := e.Data["hostname"]; ok && got == hostname {
			out = append(out, e.Message)
		}
	}
	return out
}

// awaitDecision waits until the forwarder has logged an allow or block for
// hostname. The decision is made on a stack goroutine after the guest's
// ClientHello lands, so a plain read right after the handshake attempt races it.
func (c *logCapture) awaitDecision(t *testing.T, hostname string) []string {
	t.Helper()
	deadline := time.Now().Add(forwardWindow)
	for {
		msgs := c.messagesFor(hostname)
		if containsPrefix(msgs, "allowNet TCP: allowed") || containsPrefix(msgs, "allowNet TCP: blocked") {
			return msgs
		}
		if time.Now().After(deadline) {
			t.Fatalf("no allow/block decision logged for %s within %v; logged: %v", hostname, forwardWindow, msgs)
		}
		time.Sleep(10 * time.Millisecond)
	}
}

// captureLogs installs the hook for one test and takes it back out again.
// logrus has no RemoveHook, so the previous hook set is swapped in wholesale on
// cleanup; leaving the hook registered would keep collecting every later test's
// entries in this package.
func captureLogs(t *testing.T) *logCapture {
	t.Helper()
	hook := &logCapture{}
	logger := logrus.StandardLogger()
	level := logger.GetLevel()
	previous := logger.ReplaceHooks(logrus.LevelHooks{})

	// Copy the saved set per level — re-adding hook by hook would register a
	// multi-level hook once for every level it already covered.
	restored := logrus.LevelHooks{}
	for lvl, hooks := range previous {
		restored[lvl] = append([]logrus.Hook(nil), hooks...)
	}
	logger.ReplaceHooks(restored)
	// AddHook takes the logger's lock; Hooks.Add would mutate the map while
	// gvproxy goroutines are firing hooks.
	logger.AddHook(hook)
	logger.SetLevel(logrus.DebugLevel)
	t.Cleanup(func() {
		logger.ReplaceHooks(previous)
		logger.SetLevel(level)
	})
	return hook
}

func containsPrefix(msgs []string, prefix string) bool {
	for _, m := range msgs {
		if len(m) >= len(prefix) && m[:len(prefix)] == prefix {
			return true
		}
	}
	return false
}

// nameTable is a mutable resolver seam: what the host resolver would answer
// for each name right now. Tests flip entries to simulate a destination whose
// address changes while the box is running.
type nameTable struct {
	mu    sync.Mutex
	addrs map[string][]string
}

func newNameTable(addrs map[string][]string) *nameTable {
	return &nameTable{addrs: addrs}
}

func (n *nameTable) set(name string, addrs ...string) {
	n.mu.Lock()
	defer n.mu.Unlock()
	n.addrs[name] = addrs
}

func (n *nameTable) resolve(_ context.Context, host string) ([]net.IP, error) {
	n.mu.Lock()
	defer n.mu.Unlock()
	addrs, ok := n.addrs[canonicalHostname(host)]
	if !ok {
		return nil, &net.DNSError{Err: "no such host", Name: host, IsNotFound: true}
	}
	out := make([]net.IP, 0, len(addrs))
	for _, a := range addrs {
		out = append(out, net.ParseIP(a).To4())
	}
	return out, nil
}

// startByNameNetwork wires a box whose only egress policy is allowNet and
// whose host resolver is the given table. Nothing is dialed: the decision is
// read from the forwarder's log and, where a test needs it, from a dial seam
// passed through startNetworkWithSeams instead.
func startByNameNetwork(t *testing.T, allowNet []string, names *nameTable) guestDialer {
	t.Helper()
	cfg := testGvproxyConfig()
	cfg.AllowNet = allowNet
	tap := startNetworkWithSeams(t, cfg, networkSeams{resolve: names.resolve})
	return startGuestStack(t, tap, cfg)
}

// TestInspectTCP_WildcardSubdomainOnDifferentIPThanApexIsReachable: a
// wildcard rule covers every subdomain, each of which is its own name with
// its own address. cdn.example.test lives on 198.51.100.9 while the apex is
// on 198.51.100.1; the guest must be able to reach it.
func TestInspectTCP_WildcardSubdomainOnDifferentIPThanApexIsReachable(t *testing.T) {
	const host = "cdn.example.test"
	hook := captureLogs(t)
	names := newNameTable(map[string][]string{
		"example.test": {"198.51.100.1"},
		host:           {unlistedIP},
	})

	dial := startByNameNetwork(t, []string{"*.example.test"}, names)
	_, _ = tlsHandshakeTo(t, dial, unlistedIP, host)

	msgs := hook.awaitDecision(t, host)
	if !containsPrefix(msgs, "allowNet TCP: allowed") {
		t.Fatalf("a subdomain under an allowed wildcard was refused because it does not share the apex's address; logged: %v", msgs)
	}
}

// TestInspectTCP_HostWhoseAddressChangesAfterStartIsReachable: a destination
// that moves after the box started must stay reachable — the rule names the
// host, not the address it had at boot.
func TestInspectTCP_HostWhoseAddressChangesAfterStartIsReachable(t *testing.T) {
	const host = "api.example.test"
	hook := captureLogs(t)
	names := newNameTable(map[string][]string{host: {"198.51.100.1"}})

	dial := startByNameNetwork(t, []string{host}, names)

	// Control: the address the name had at start is reachable on any tree.
	_, _ = tlsHandshakeTo(t, dial, "198.51.100.1", host)
	if msgs := hook.awaitDecision(t, host); !containsPrefix(msgs, "allowNet TCP: allowed") {
		t.Fatalf("control failed: the start-time address was refused; logged: %v", msgs)
	}

	// The host moves. The guest resolves again, gets the new address, connects.
	names.set(host, unlistedIP)
	before := len(hook.messagesFor(host))
	_, _ = tlsHandshakeTo(t, dial, unlistedIP, host)

	msgs := hook.awaitDecision(t, host)[before:]
	if !containsPrefix(msgs, "allowNet TCP: allowed") {
		t.Fatalf("after the host changed address, the connection was refused; logged: %v", msgs)
	}
}

// awaitDial waits for the forwarder's dial seam to be used once. The dial
// happens on a stack goroutine after the decision is logged.
func awaitDial(t *testing.T, rec *dialRecorder) []string {
	t.Helper()
	deadline := time.Now().Add(forwardWindow)
	for {
		if dialed := rec.snapshot(); len(dialed) > 0 {
			return dialed
		}
		if time.Now().After(deadline) {
			t.Fatal("the forwarder never dialed upstream")
		}
		time.Sleep(10 * time.Millisecond)
	}
}

// TestInspectTCP_DialsResolvedAddressNotGuestAddress is the domain-fronting
// property, now held by construction: a guest that dials an attacker's
// address while presenting an allowed SNI reaches the allowed host, because
// the gateway dials what the name resolves to and never what the guest chose.
func TestInspectTCP_DialsResolvedAddressNotGuestAddress(t *testing.T) {
	const host = "allowed.example"
	names := newNameTable(map[string][]string{host: {"198.51.100.1"}})
	rec := &dialRecorder{fail: map[string]error{}}
	cfg := testGvproxyConfig()
	cfg.AllowNet = []string{host}
	tap := startNetworkWithSeams(t, cfg, networkSeams{resolve: names.resolve, dial: rec.dial})
	dial := startGuestStack(t, tap, cfg)

	_, _ = tlsHandshakeTo(t, dial, unlistedIP, host) // 198.51.100.9 is the attacker's address

	dialed := awaitDial(t, rec)
	if len(dialed) != 1 || dialed[0] != "tcp4 198.51.100.1:443" {
		t.Fatalf("gateway dialed %v; it must dial the name's own address 198.51.100.1:443 and never the guest's 198.51.100.9", dialed)
	}
}

// TestInspectTCP_IPRuleStillDialsGuestAddress: a destination allowed by an
// IP/CIDR rule is dialed exactly as the guest addressed it, NAT applied —
// the path host.boxlite.internal depends on. Secrets are configured so :443
// goes through inspection instead of the standard forward.
func TestInspectTCP_IPRuleStillDialsGuestAddress(t *testing.T) {
	const probeSNI = "cidr-probe.test"
	rec := &dialRecorder{fail: map[string]error{}}
	cfg := testGvproxyConfig()
	cfg.AllowNet = []string{coveringCIDR}
	tap := startNetworkWithSeams(t, cfg, networkSeams{
		ca:            newTestCA(t),
		secretMatcher: NewSecretHostMatcher([]SecretConfig{{Name: "k", Hosts: []string{"secret.example"}, Placeholder: "<S>", Headers: map[string]string{"Authorization": "Bearer {value}"}, Value: "v"}}),
		dial:          rec.dial,
	})
	dial := startGuestStack(t, tap, cfg)

	_, _ = tlsHandshakeTo(t, dial, unlistedIP, probeSNI)

	// unlistedIP is NAT-mapped to loopback by the harness, as the host alias is
	// in a box; the by-address dial must carry that translation.
	dialed := awaitDial(t, rec)
	if len(dialed) != 1 || dialed[0] != "tcp 127.0.0.1:443" {
		t.Fatalf("gateway dialed %v; an IP-rule match must dial the guest's (NAT-translated) address", dialed)
	}
}

// TestInspectTCP_ResolvedPrivateAddressRefusedUnlessListed: a public name
// that resolves into a private range is not dialed on the strength of the
// hostname rule alone; listing the range grants it.
func TestInspectTCP_ResolvedPrivateAddressRefusedUnlessListed(t *testing.T) {
	const host = "internal.example"
	names := newNameTable(map[string][]string{host: {"10.0.0.5"}})

	t.Run("hostname rule alone", func(t *testing.T) {
		hook := captureLogs(t)
		rec := &dialRecorder{fail: map[string]error{}}
		cfg := testGvproxyConfig()
		cfg.AllowNet = []string{host}
		tap := startNetworkWithSeams(t, cfg, networkSeams{resolve: names.resolve, dial: rec.dial})
		dial := startGuestStack(t, tap, cfg)

		_, _ = tlsHandshakeTo(t, dial, unlistedIP, host)

		deadline := time.Now().Add(forwardWindow)
		for !containsPrefix(hook.messagesFor(host), "allowNet TCP: blocked (resolved address unroutable)") {
			if time.Now().After(deadline) {
				t.Fatalf("expected the private answer to be refused; logged %v, dialed %v", hook.messagesFor(host), rec.snapshot())
			}
			time.Sleep(10 * time.Millisecond)
		}
		if dialed := rec.snapshot(); len(dialed) != 0 {
			t.Fatalf("a private answer must not be dialed, got %v", dialed)
		}
	})

	t.Run("range listed", func(t *testing.T) {
		rec := &dialRecorder{fail: map[string]error{}}
		cfg := testGvproxyConfig()
		cfg.AllowNet = []string{host, "10.0.0.0/8"}
		tap := startNetworkWithSeams(t, cfg, networkSeams{resolve: names.resolve, dial: rec.dial})
		dial := startGuestStack(t, tap, cfg)

		_, _ = tlsHandshakeTo(t, dial, unlistedIP, host)

		if dialed := awaitDial(t, rec); len(dialed) != 1 || dialed[0] != "tcp4 10.0.0.5:443" {
			t.Fatalf("with the range listed the gateway must dial 10.0.0.5:443, got %v", dialed)
		}
	})
}

// TestInspectTCP_HostHeaderIPLiteralIsNotAHostname: an IP literal in the
// Host header names no host, so under hostname-only rules it is blocked; it
// must not become a way for the guest to choose the dialed address.
func TestInspectTCP_HostHeaderIPLiteralIsNotAHostname(t *testing.T) {
	hook := captureLogs(t)
	rec := &dialRecorder{fail: map[string]error{}}
	cfg := testGvproxyConfig()
	cfg.AllowNet = []string{"api.example.test"}
	tap := startNetworkWithSeams(t, cfg, networkSeams{dial: rec.dial})
	dial := startGuestStack(t, tap, cfg)

	conn, err := dial(unlistedIP, 80)
	if err != nil {
		t.Fatalf("guest dial: %v", err)
	}
	defer conn.Close()
	_ = conn.SetDeadline(time.Now().Add(5 * time.Second))
	if _, err := conn.Write([]byte("GET / HTTP/1.1\r\nHost: " + unlistedIP + "\r\n\r\n")); err != nil {
		t.Fatalf("write request: %v", err)
	}

	msgs := hook.awaitDecision(t, "")
	if !containsPrefix(msgs, "allowNet TCP: blocked") {
		t.Fatalf("an IP-literal Host header must be blocked under hostname-only rules; logged %v", msgs)
	}
	if dialed := rec.snapshot(); len(dialed) != 0 {
		t.Fatalf("nothing may be dialed, got %v", dialed)
	}
}

// TestInspectTCP_MitmDialsByName: the credential goes to the host the secret
// names, not to the address the guest connected to.
func TestInspectTCP_MitmDialsByName(t *testing.T) {
	const host = "secret.example"
	names := newNameTable(map[string][]string{host: {"198.51.100.1"}})
	rec := &dialRecorder{fail: map[string]error{}}
	cfg := testGvproxyConfig()
	cfg.AllowNet = []string{coveringCIDR}
	tap := startNetworkWithSeams(t, cfg, networkSeams{
		ca:            newTestCA(t),
		secretMatcher: NewSecretHostMatcher([]SecretConfig{{Name: "k", Hosts: []string{host}, Placeholder: "<S>", Headers: map[string]string{"Authorization": "Bearer {value}"}, Value: "v"}}),
		resolve:       names.resolve,
		dial:          rec.dial,
	})
	dial := startGuestStack(t, tap, cfg)

	conn, err := dial(unlistedIP, 443)
	if err != nil {
		t.Fatalf("guest dial: %v", err)
	}
	defer conn.Close()
	_ = conn.SetDeadline(time.Now().Add(5 * time.Second))
	tlsConn := tls.Client(conn, &tls.Config{ServerName: host, InsecureSkipVerify: true})
	if err := tlsConn.Handshake(); err != nil {
		t.Fatalf("TLS handshake with the MITM proxy: %v", err)
	}
	if issuer := tlsConn.ConnectionState().PeerCertificates[0].Issuer.CommonName; issuer != "BoxLite Test CA" {
		t.Fatalf("leaf should be issued by the box CA, got %q", issuer)
	}
	// The proxy only dials upstream once a request arrives.
	_, _ = tlsConn.Write([]byte("GET / HTTP/1.1\r\nHost: " + host + "\r\n\r\n"))

	if dialed := awaitDial(t, rec); dialed[0] != "tcp4 198.51.100.1:443" {
		t.Fatalf("MITM dialed %v; it must dial the secret host's own address", dialed)
	}
}

// TestInspectTCP_ResolvableUnlistedNameIsRefused: DNS no longer gates
// anything, so a name outside the allowlist resolves for the guest like any
// other name. The refusal happens here instead, when the gateway decides what
// to dial. The name table deliberately holds an address for it: resolution was
// available and is not the reason the connection was refused.
func TestInspectTCP_ResolvableUnlistedNameIsRefused(t *testing.T) {
	const host = "blocked.test"
	hook := captureLogs(t)
	rec := &dialRecorder{}
	cfg := testGvproxyConfig()
	cfg.AllowNet = []string{"api.example.test"}
	names := newNameTable(map[string][]string{
		host:               {"198.51.100.9"},
		"api.example.test": {"198.51.100.1"},
	})
	tap := startNetworkWithSeams(t, cfg, networkSeams{resolve: names.resolve, dial: rec.dial})
	dial := startGuestStack(t, tap, cfg)

	_, _ = tlsHandshakeTo(t, dial, unlistedIP, host)

	if msgs := hook.awaitDecision(t, host); !containsPrefix(msgs, "allowNet TCP: blocked") {
		t.Fatalf("an unlisted name must be refused at connect time; logged %v", msgs)
	}
	if dialed := rec.snapshot(); len(dialed) != 0 {
		t.Fatalf("nothing may be dialed for an unlisted name, got %v", dialed)
	}
}

// TestInspectAndForward_DialSemBoundsForwardAndReleasesAfterDial verifies that
// inspectAndForward (for both :443 SNI and :80 Host) shares dialSem: peek does
// not consume a slot, an in-flight dial occupies a slot and causes concurrent
// excess dials to fail fast and close cleanly, and relay does not hold the slot.
func TestInspectAndForward_DialSemBoundsForwardAndReleasesAfterDial(t *testing.T) {
	for _, tc := range []struct {
		name string
		port uint16
		send func(net.Conn, string) error
	}{
		{
			name: "https-443",
			port: 443,
			send: func(c net.Conn, host string) error {
				tlsConn := tls.Client(c, &tls.Config{ServerName: host, InsecureSkipVerify: true})
				_ = tlsConn.SetDeadline(time.Now().Add(200 * time.Millisecond))
				err := tlsConn.Handshake()
				_ = c.SetDeadline(time.Time{})
				// Trigger ClientHello transmission; timeout is expected while upstream dial is paused.
				if err != nil {
					var netErr net.Error
					if errors.As(err, &netErr) && netErr.Timeout() {
						return nil
					}
				}
				return err
			},
		},
		{
			name: "http-80",
			port: 80,
			send: func(c net.Conn, host string) error {
				_, err := c.Write([]byte("GET / HTTP/1.1\r\nHost: " + host + "\r\n\r\n"))
				return err
			},
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			const host = "allowed.example"
			restore := maxInFlightUpstreamDials
			maxInFlightUpstreamDials = 1
			t.Cleanup(func() { maxInFlightUpstreamDials = restore })

			names := newNameTable(map[string][]string{host: {"198.51.100.1"}})
			entered := make(chan struct{}, 4)
			release := make(chan struct{})
			var releaseOnce sync.Once
			t.Cleanup(func() { releaseOnce.Do(func() { close(release) }) })

			var dialCalls atomic.Int32
			var relayDone chan struct{}
			var relayDoneMu sync.Mutex

			cfg := testGvproxyConfig()
			cfg.AllowNet = []string{host}
			tap := startNetworkWithSeams(t, cfg, networkSeams{
				resolve: names.resolve,
				dial: func(ctx context.Context, _, _ string) (net.Conn, error) {
					n := dialCalls.Add(1)
					if n == 1 {
						entered <- struct{}{}
						select {
						case <-release:
							c1, c2 := net.Pipe()
							done := make(chan struct{})
							relayDoneMu.Lock()
							relayDone = done
							relayDoneMu.Unlock()
							go func() {
								defer c2.Close()
								defer close(done)
								buf := make([]byte, 512)
								_, _ = c2.Read(buf)
								_, _ = c2.Write([]byte("relay-ok"))
								// Keep upstream open while the next connection acquires dialSem.
								_, _ = io.Copy(io.Discard, c2)
							}()
							return c1, nil
						case <-ctx.Done():
							return nil, ctx.Err()
						}
					}
					entered <- struct{}{}
					c1, c2 := net.Pipe()
					go func() {
						defer c2.Close()
						_, _ = io.Copy(io.Discard, c2)
					}()
					return c1, nil
				},
			})
			guestDial := startGuestStack(t, tap, cfg)

			// 1. Conn #1 stays idle in SNI/Host peek and must NOT consume dialSem.
			peekConn, err := guestDial(unlistedIP, tc.port)
			if err != nil {
				t.Fatalf("peek guest dial: %v", err)
			}
			defer peekConn.Close()

			// 2. Conn #2 sends SNI/Host and occupies the sole dialSem slot inside dial().
			firstConn, err := guestDial(unlistedIP, tc.port)
			if err != nil {
				t.Fatalf("first guest dial: %v", err)
			}
			defer firstConn.Close()
			if err := tc.send(firstConn, host); err != nil {
				t.Fatalf("first send: %v", err)
			}
			select {
			case <-entered:
			case <-time.After(forwardWindow):
				t.Fatal("first inspect connection never entered upstream dial; peek may have held dialSem")
			}

			// 3. Conn #3 must be rejected quickly and closed without invoking dial().
			thirdConn, err := guestDial(unlistedIP, tc.port)
			if err != nil {
				t.Fatalf("third guest dial: %v", err)
			}
			defer thirdConn.Close()
			if tc.port == 80 {
				if err := tc.send(thirdConn, host); err != nil {
					t.Fatalf("third send: %v", err)
				}
			} else {
				tlsConn := tls.Client(thirdConn, &tls.Config{ServerName: host, InsecureSkipVerify: true})
				_ = tlsConn.SetDeadline(time.Now().Add(2 * time.Second))
				if err := tlsConn.Handshake(); err == nil {
					t.Fatal("expected rejected TLS connection to fail handshake")
				}
			}
			_ = thirdConn.SetReadDeadline(time.Now().Add(2 * time.Second))
			var one [1]byte
			_, readErr := thirdConn.Read(one[:])
			if readErr == nil {
				t.Fatal("expected rejected connection to be closed")
			}
			var netErr net.Error
			if errors.As(readErr, &netErr) && netErr.Timeout() {
				t.Fatalf("rejected inspect connection hung until timeout: %v", readErr)
			}
			if got := dialCalls.Load(); got != 1 {
				t.Fatalf("dial calls while saturated = %d, want 1", got)
			}

			// 4. Release conn #2's dial so it enters active relay; dialSem must be freed immediately.
			releaseOnce.Do(func() { close(release) })
			_ = firstConn.SetReadDeadline(time.Now().Add(2 * time.Second))
			buf := make([]byte, len("relay-ok"))
			if _, err := io.ReadFull(firstConn, buf); err != nil {
				t.Fatalf("first connection relay read: %v", err)
			}
			if string(buf) != "relay-ok" {
				t.Fatalf("first connection relay payload = %q, want %q", string(buf), "relay-ok")
			}

			// 5. While conn #2 is still in relay, conn #4 acquires dialSem and dials upstream.
			fourthConn, err := guestDial(unlistedIP, tc.port)
			if err != nil {
				t.Fatalf("fourth guest dial: %v", err)
			}
			defer fourthConn.Close()
			if err := tc.send(fourthConn, host); err != nil {
				t.Fatalf("fourth send: %v", err)
			}
			select {
			case <-entered:
			case <-time.After(forwardWindow):
				t.Fatal("fourth inspect connection could not dial while first was relaying; dialSem leaked")
			}
			if got := dialCalls.Load(); got < 2 {
				t.Fatalf("dial calls after slot release = %d, want >= 2", got)
			}

			_ = firstConn.Close()
			relayDoneMu.Lock()
			done := relayDone
			relayDoneMu.Unlock()
			if done != nil {
				select {
				case <-done:
				case <-time.After(forwardWindow):
					t.Fatal("relay goroutine did not exit after closing guest connection")
				}
			}
		})
	}
}

// TestInspectAndForward_MitmUsesDialSemAndReleasesAfterDial verifies that MITM
// connections do not hold dialSem during SNI peek or client TLS handshake, fail
// fast with 502 when dialSem is saturated, and release dialSem immediately once
// the upstream dial returns (before upstream TLS handshake or relay).
func TestInspectAndForward_MitmUsesDialSemAndReleasesAfterDial(t *testing.T) {
	const host = "secret.example"
	restore := maxInFlightUpstreamDials
	maxInFlightUpstreamDials = 1
	t.Cleanup(func() { maxInFlightUpstreamDials = restore })

	names := newNameTable(map[string][]string{host: {"198.51.100.1"}})
	entered := make(chan struct{}, 4)
	release := make(chan struct{})
	var releaseOnce sync.Once
	t.Cleanup(func() { releaseOnce.Do(func() { close(release) }) })

	var dialCalls atomic.Int32
	var blockFirst atomic.Bool
	blockFirst.Store(true)
	upstreamClientHello := make(chan struct{}, 1)
	var helloDone chan struct{}
	var helloDoneMu sync.Mutex
	ca := newTestCA(t)

	cfg := testGvproxyConfig()
	cfg.AllowNet = []string{coveringCIDR}
	tap := startNetworkWithSeams(t, cfg, networkSeams{
		ca:            ca,
		secretMatcher: NewSecretHostMatcher([]SecretConfig{{Name: "k", Hosts: []string{host}, Placeholder: "<S>", Headers: map[string]string{"Authorization": "Bearer {value}"}, Value: "v"}}),
		resolve:       names.resolve,
		dial: func(ctx context.Context, _, addr string) (net.Conn, error) {
			n := dialCalls.Add(1)
			if blockFirst.Load() && n == 1 {
				entered <- struct{}{}
				select {
				case <-release:
					return nil, errors.New("released slot holder")
				case <-ctx.Done():
					return nil, ctx.Err()
				}
			}
			if addr == "198.51.100.1:443" {
				// Return a live pipe that waits for upstream TLS ClientHello so the
				// test proves boundedDial has already returned and released dialSem
				// before checking the next dial.
				c1, c2 := net.Pipe()
				done := make(chan struct{})
				helloDoneMu.Lock()
				helloDone = done
				helloDoneMu.Unlock()
				t.Cleanup(func() {
					_ = c1.Close()
					_ = c2.Close()
					<-done
				})
				go func() {
					defer close(done)
					var buf [1]byte
					if _, err := c2.Read(buf[:]); err == nil {
						select {
						case upstreamClientHello <- struct{}{}:
						default:
						}
					}
					_, _ = io.Copy(io.Discard, c2)
				}()
				return c1, nil
			}
			entered <- struct{}{}
			return nil, errors.New("post-mitm dial completed")
		},
	})
	guestDial := startGuestStack(t, tap, cfg)

	// 1. Occupy the sole dialSem slot BEFORE opening the MITM connection.
	holderErrCh := make(chan error, 1)
	go func() {
		c, dialErr := guestDial(unlistedIP, 8080)
		if dialErr == nil {
			_ = c.Close()
		}
		holderErrCh <- dialErr
	}()
	select {
	case <-entered:
	case <-time.After(forwardWindow):
		t.Fatal("slot-holder dial never entered")
	}

	// 2. While dialSem is occupied, open MITM conn and complete guest TLS handshake
	// (proves SNI peek and client TLS handshake do NOT hold dialSem).
	mitmRaw, err := guestDial(unlistedIP, 443)
	if err != nil {
		t.Fatalf("MITM guest dial while saturated: %v", err)
	}
	defer mitmRaw.Close()
	_ = mitmRaw.SetDeadline(time.Now().Add(5 * time.Second))
	mitmTLS := tls.Client(mitmRaw, &tls.Config{ServerName: host, InsecureSkipVerify: true})
	if err := mitmTLS.Handshake(); err != nil {
		t.Fatalf("MITM TLS handshake while saturated: %v", err)
	}

	// 3. Sending an HTTP request over MITM while dialSem is full must fail fast with 502.
	req, _ := http.NewRequest("GET", "https://"+host+"/", nil)
	if err := req.Write(mitmTLS); err != nil {
		t.Fatalf("write MITM request: %v", err)
	}
	resp, err := http.ReadResponse(bufio.NewReader(mitmTLS), req)
	if err != nil {
		t.Fatalf("read MITM response while saturated: %v", err)
	}
	resp.Body.Close()
	if resp.StatusCode != http.StatusBadGateway {
		t.Fatalf("MITM status while saturated = %d, want %d", resp.StatusCode, http.StatusBadGateway)
	}
	if got := dialCalls.Load(); got != 1 {
		t.Fatalf("dial calls while saturated = %d, want 1", got)
	}

	// 4. Release slot holder; next MITM request enters upstream dial and must
	// have returned & released dialSem by the time upstream receives ClientHello.
	blockFirst.Store(false)
	releaseOnce.Do(func() { close(release) })
	select {
	case holderErr := <-holderErrCh:
		if holderErr == nil {
			t.Fatal("expected slot holder to fail with RST after release")
		}
	case <-time.After(forwardWindow):
		t.Fatal("slot holder did not exit after release")
	}

	req2, _ := http.NewRequest("GET", "https://"+host+"/after", nil)
	if err := req2.Write(mitmTLS); err != nil {
		t.Fatalf("write second MITM request: %v", err)
	}
	select {
	case <-upstreamClientHello:
	case <-time.After(forwardWindow):
		t.Fatal("MITM upstream never received ClientHello after slot release")
	}

	// While MITM's upstream TLS handshake is stalled on the pipe, another dial acquires dialSem.
	nextDial := make(chan struct{}, 1)
	go func() {
		c, dialErr := guestDial(unlistedIP, 8080)
		if dialErr == nil {
			_ = c.Close()
		}
		nextDial <- struct{}{}
	}()
	select {
	case <-entered:
	case <-time.After(forwardWindow):
		t.Fatal("subsequent dial blocked while MITM was post-dial; dialSem was not released when dial returned")
	}
	select {
	case <-nextDial:
	case <-time.After(forwardWindow):
		t.Fatal("subsequent dial did not finish after entering dialer")
	}
	helloDoneMu.Lock()
	if helloDone == nil {
		t.Fatal("expected MITM upstream pipe goroutine to start")
	}
	helloDoneMu.Unlock()
}
