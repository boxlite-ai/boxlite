package main

import (
	"context"
	"net"
	"net/http"
	"net/netip"
	"os"
	"os/exec"
	"runtime"
	"strconv"
	"syscall"
	"testing"
	"time"

	"golang.org/x/sys/unix"
)

const (
	managedSource = "2600:1900::2"
	managedPeer   = "2606:4700::99"
)

var managedVIPs = []string{"2600:2d00:2:10a0::1", "2600:2d00:2:20a0::1"}

func runIP(t *testing.T, args ...string) {
	t.Helper()
	if out, err := exec.Command("ip", args...).CombinedOutput(); err != nil {
		t.Fatalf("ip %v: %v: %s", args, err, out)
	}
}

// Create the listeners in a second namespace. Their sockets stay there after
// the caller returns to the Runner namespace, so the peer sees real packets.
func managedListeners(t *testing.T) (*net.TCPListener, *net.UDPConn) {
	t.Helper()
	ifaces, err := net.Interfaces()
	if err != nil || len(ifaces) != 1 || ifaces[0].Name != "lo" {
		t.Fatalf("requires a fresh network namespace: %v %v", ifaces, err)
	}
	peer := exec.Command("sleep", "60")
	peer.SysProcAttr = &syscall.SysProcAttr{Cloneflags: syscall.CLONE_NEWNET}
	if err := peer.Start(); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = peer.Process.Kill(); _ = peer.Wait() })
	pid := strconv.Itoa(peer.Process.Pid)
	runIP(t, "link", "add", "runner0", "type", "veth", "peer", "name", "peer0", "netns", pid)
	runIP(t, "link", "set", "runner0", "up")
	runIP(t, "addr", "add", "10.8.0.2/24", "dev", "runner0")
	runIP(t, "-6", "addr", "add", managedSource+"/64", "dev", "runner0", "nodad")
	runIP(t, "-6", "route", "add", "default", "dev", "runner0")

	runtime.LockOSThread()
	defer runtime.UnlockOSThread()
	original, err := os.Open("/proc/thread-self/ns/net")
	if err != nil {
		t.Fatal(err)
	}
	defer original.Close()
	remote, err := os.Open("/proc/" + pid + "/ns/net")
	if err != nil {
		t.Fatal(err)
	}
	defer remote.Close()
	if err := unix.Setns(int(remote.Fd()), unix.CLONE_NEWNET); err != nil {
		t.Fatal(err)
	}
	defer func() {
		if err := unix.Setns(int(original.Fd()), unix.CLONE_NEWNET); err != nil {
			t.Fatal(err)
		}
	}()
	runIP(t, "link", "set", "peer0", "up")
	runIP(t, "-6", "addr", "add", managedPeer+"/64", "dev", "peer0", "nodad")
	for _, vip := range managedVIPs {
		runIP(t, "-6", "addr", "add", vip+"/128", "dev", "peer0", "nodad")
	}
	runIP(t, "-6", "route", "add", "default", "dev", "peer0")
	tcp, err := net.ListenTCP("tcp6", &net.TCPAddr{IP: net.IPv6unspecified, Port: 443})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { tcp.Close() })
	udp, err := net.ListenUDP("udp6", &net.UDPAddr{IP: net.IPv6unspecified, Port: 443})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { udp.Close() })
	return tcp, udp
}

func checkBoundDevice(t *testing.T, conn net.Conn) {
	t.Helper()
	raw, err := conn.(*cloudScopedConn).Conn.(syscall.Conn).SyscallConn()
	if err != nil {
		t.Fatal(err)
	}
	var device string
	var sockErr error
	if err := raw.Control(func(fd uintptr) {
		device, sockErr = unix.GetsockoptString(int(fd), unix.SOL_SOCKET, unix.SO_BINDTODEVICE)
	}); err != nil || sockErr != nil || device != "runner0" {
		t.Fatalf("bound device %q: %v %v", device, sockErr, err)
	}
}

func TestManagedLinuxSockets(t *testing.T) {
	if os.Getenv("BOXLITE_TEST_MANAGED_NET") != "1" {
		t.Skip("requires an isolated Linux network namespace")
	}
	// The new network namespace has no default IPv6 route.
	t.Run("local confirmation needs a route", func(t *testing.T) {
		cfg := dualConfig()
		tap := startNetworkWith(t, cfg)
		tap.policy.transport.link.guard = platformGuard{}
		confirmLink(t, tap, cfg.IPv6, http.StatusConflict)
		if tap.policy.transport.link.ready() {
			t.Fatal("confirmed native forwarding without a route")
		}
	})
	tcp, udp := managedListeners(t)
	cfg := testGvproxyConfig()
	cfg.CloudScope = &cloudScope{Version: 1, Stage: "dev", Box: "test",
		Runner: "10.8.0.0/24", RunnerIPv6: "2600:1900::/64"}
	if err := cfg.preparePlatformScope(); err != nil {
		t.Fatal(err)
	}
	uplink, err := cfg.CloudScope.ipv6Uplink(t.Context())
	if err != nil {
		t.Fatal(err)
	}
	cfg.guard.uplink = uplink
	filter, err := (&outboundPolicy{Mode: "enabled", AllowNet: []string{"::/0"}}).filter(true)
	if err != nil {
		t.Fatal(err)
	}
	d, err := newEgressDialer(filter, cfg.Subnet)
	if err != nil {
		t.Fatal(err)
	}
	d.guard = cfg.guard
	d.nativeReady = func() bool { return true }
	t.Run("explicit deny covers direct and resolved destinations", func(t *testing.T) {
		restricted := *d
		denied, err := (&outboundPolicy{Mode: "enabled", DenyNet: managedVIPs[:]}).filter(true)
		if err != nil {
			t.Fatal(err)
		}
		restricted.filter = denied
		const host = "secret.example"
		matcher := NewSecretHostMatcher([]SecretConfig{{Hosts: []string{host}}})
		route, destination := decideTCPInspectRoute(observedName{name: host, tls: true}, net.ParseIP(managedPeer), 443, filter, matcher)
		if route != tcpInspectMitm || destination != egressByName {
			t.Fatal("secret route did not select hostname dialing")
		}
		for _, vip := range managedVIPs {
			addr := netip.MustParseAddr(vip)
			for _, proto := range []string{"tcp", "udp"} {
				target := egressTarget{Protocol: proto, PolicyIP: addr, ConnectionIP: addr, Port: 443}
				if conn, err := restricted.dialTarget(t.Context(), proto, target); err == nil {
					conn.Close()
					t.Errorf("opened %s to %s", proto, vip)
				}
			}
			restricted.resolveFamily = func(_ context.Context, family, _ string) ([]net.IP, error) {
				if family == "ip6" {
					return []net.IP{net.ParseIP(vip)}, nil
				}
				return nil, nil
			}
			target := egressTarget{Hostname: host, PolicyIP: netip.MustParseAddr(managedPeer), Port: 443}
			if conn, err := restricted.byName(target)(t.Context()); err == nil {
				conn.Close()
				t.Errorf("secret hostname reached %s", vip)
			}
		}
	})
	ip := netip.MustParseAddr(managedPeer)
	for _, proto := range []string{"tcp", "udp"} {
		t.Run(proto, func(t *testing.T) {
			port := tcp.Addr().(*net.TCPAddr).AddrPort().Port()
			if proto == "udp" {
				port = udp.LocalAddr().(*net.UDPAddr).AddrPort().Port()
			}
			target := egressTarget{Protocol: proto, PolicyIP: ip, ConnectionIP: ip, Port: port}
			dial := func() (net.Conn, error) {
				ctx, cancel := context.WithTimeout(t.Context(), 2*time.Second)
				defer cancel()
				return d.dialTarget(ctx, proto, target)
			}
			for _, loss := range []string{"route", "source", "restored"} {
				conn, err := dial()
				if err != nil {
					t.Fatalf("%s dial: %v", loss, err)
				}
				defer conn.Close()
				checkBoundDevice(t, conn)
				var stream *net.TCPConn
				if proto == "tcp" {
					tcp.SetDeadline(time.Now().Add(time.Second))
					stream, err = tcp.AcceptTCP()
					if err != nil {
						t.Fatal(err)
					}
					defer stream.Close()
				}
				read := func(timeout time.Duration) (byte, netip.Addr, int, error) {
					var payload [1]byte
					deadline := time.Now().Add(timeout)
					if stream != nil {
						stream.SetReadDeadline(deadline)
						n, err := stream.Read(payload[:])
						return payload[0], stream.RemoteAddr().(*net.TCPAddr).AddrPort().Addr(), n, err
					}
					udp.SetReadDeadline(deadline)
					n, peer, err := udp.ReadFromUDPAddrPort(payload[:])
					return payload[0], peer.Addr(), n, err
				}
				if _, err = conn.Write([]byte{'a'}); err != nil {
					t.Fatal(err)
				}
				data, source, n, err := read(time.Second)
				if err != nil || n != 1 || data != 'a' || source.String() != managedSource {
					t.Fatalf("read %q from %s: %v", data, source, err)
				}
				t.Logf("%s: received from %s on runner0", loss, source)
				if loss == "restored" {
					break
				}
				if loss == "route" {
					runIP(t, "-6", "route", "del", "default", "dev", "runner0")
				} else {
					runIP(t, "-6", "addr", "del", managedSource+"/64", "dev", "runner0")
				}
				if n, err := conn.Write([]byte{'b'}); n != 0 || err == nil {
					t.Fatalf("write after %s loss: %d %v", loss, n, err)
				}
				if extra, err := dial(); err == nil {
					extra.Close()
					t.Fatalf("dial after %s loss", loss)
				}
				if _, _, n, err := read(100 * time.Millisecond); n != 0 || err == nil {
					t.Fatalf("received bytes after %s loss", loss)
				}
				if loss == "route" {
					runIP(t, "-6", "route", "add", "default", "dev", "runner0")
				} else {
					runIP(t, "-6", "addr", "add", managedSource+"/64", "dev", "runner0", "nodad")
				}
			}
		})
	}
}
