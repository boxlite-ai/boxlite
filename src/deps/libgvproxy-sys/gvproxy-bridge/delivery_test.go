package main

import (
	"bytes"
	"context"
	"net"
	"net/http"
	"sync"
	"syscall"
	"testing"
	"time"

	"github.com/containers/gvisor-tap-vsock/pkg/tap"
	"github.com/containers/gvisor-tap-vsock/pkg/types"
	"gvisor.dev/gvisor/pkg/buffer"
	"gvisor.dev/gvisor/pkg/tcpip/header"
	"gvisor.dev/gvisor/pkg/tcpip/stack"
)

type observedGate struct {
	types.DeliveryGate
	captured chan struct{}
}

func (g observedGate) Capture() func() bool {
	admit := g.DeliveryGate.Capture()
	g.captured <- struct{}{}
	return admit
}

type deliveryPeer struct {
	*fakeConn
	connected chan struct{}
}

func (p *deliveryPeer) LocalAddr() net.Addr  { return &net.IPAddr{} }
func (p *deliveryPeer) RemoteAddr() net.Addr { return &net.IPAddr{} }
func (p *deliveryPeer) Read(b []byte) (int, error) {
	close(p.connected)
	return p.fakeConn.Read(b)
}

func waitDelivery(t *testing.T, ready func() bool) {
	t.Helper()
	for end := time.Now().Add(3 * time.Second); !ready(); time.Sleep(time.Millisecond) {
		if time.Now().After(end) {
			t.Fatal("delivery did not reach the expected boundary")
		}
	}
}

func TestIPv4DeliveryInterval(t *testing.T) {
	for _, path := range []string{"switch", "pacer", "retry"} {
		for _, mode := range []string{"enabled", "disabled", "reenabled", "failed"} {
			t.Run(path+"/"+mode, func(t *testing.T) {
				link := startNetwork(t, nil)
				sw := tap.NewSwitch(false, 1500)
				captures := make(chan struct{}, 2)
				sw.Delivery = observedGate{link.policy.config.Delivery, captures}
				started, release := make(chan struct{}), make(chan struct{})
				resume := sync.OnceFunc(func() { close(release) })
				var first sync.Once
				peer := &deliveryPeer{newFakeConn(func(b []byte) (int, error) {
					n, err := len(b), error(nil)
					first.Do(func() {
						close(started)
						<-release
						if path == "retry" {
							n, err = 0, syscall.ENOBUFS
						}
					})
					return n, err
				}), make(chan struct{})}
				var conn net.Conn = peer
				var paced *shapedConn
				if path != "switch" {
					paced = newShapedConn(peer, 4, &RateLimitConfig{RX: bucketCfg(1_000_000, 100)}, nil)
					conn = paced
				}
				done := make(chan struct{})
				go func() {
					defer close(done)
					_ = sw.Accept(context.Background(), conn, types.QemuProtocol)
				}()
				defer func() { resume(); _ = conn.Close(); <-done }()
				<-peer.connected
				frame := udpFrame(t, unlistedIP, 1234, []byte(probePayload))
				copy(frame[:6], header.EthernetBroadcastAddress)
				send := func() {
					pkt := stack.NewPacketBuffer(stack.PacketBufferOptions{Payload: buffer.MakeWithData(bytes.Clone(frame))})
					defer pkt.DecRef()
					sw.DeliverNetworkPacket(header.IPv4ProtocolNumber, pkt)
				}
				var writers sync.WaitGroup
				writers.Go(send)
				<-started
				want := 1
				if path == "switch" {
					writers.Go(send)
					waitDelivery(t, func() bool { return len(captures) == 2 })
				} else if path == "pacer" {
					send()
				} else {
					want = 0
				}
				switch mode {
				case "enabled":
					want++
				case "failed":
					failDisableNIC(t, link)
				default:
					replacePolicy(t, link, `{"mode":"disabled"}`, http.StatusOK)
					if mode == "reenabled" {
						replacePolicy(t, link, `{"mode":"enabled","deny_net":[]}`, http.StatusOK)
					}
				}
				resume()
				writers.Wait()
				if paced != nil {
					count := int64(2)
					if path == "retry" {
						count = 1
					}
					waitDelivery(t, func() bool {
						s := paced.stats.snapshot()
						return s.RxDeliveredBytes/int64(len(frame))+s.RxDroppedFrames == count
					})
					s := paced.stats.snapshot()
					drops := count - int64(want)
					if s.RxDroppedFrames != drops || s.RxDroppedBytes != drops*int64(len(frame)+4) || s.RxDeliveredBytes != int64(want*len(frame)) {
						t.Errorf("delivery counters %+v, want %d delivered and %d dropped", s, want, drops)
					}
				}
				if got := len(peer.frames()); got != want {
					t.Errorf("physical link received %d frames, want %d", got, want)
				}
			})
		}
	}
}

type sampledGate struct {
	*deliveryGate
	probe func(context.Context) bool
}

func (g sampledGate) Frame(_ []byte, native bool) (func() bool, func(context.Context) bool) {
	if native {
		return nil, g.probe
	}
	return nil, nil
}

func TestNativeAttemptRechecksRoute(t *testing.T) {
	for _, mode := range []string{"unpaced", "paced"} {
		t.Run(mode, func(t *testing.T) {
			sw := tap.NewSwitch(false, 1500)
			gate := &deliveryGate{}
			gate.SetEnabled(true)
			probes := make(chan struct{}, 4)
			sw.Delivery = sampledGate{gate, func(context.Context) bool { probes <- struct{}{}; return len(probes) == 1 }}
			sw.ConfigureIPv6(nil, &types.IPv6Link{AllowTraffic: func() bool { return true }})
			first := make(chan struct{})
			var once sync.Once
			peer := &deliveryPeer{newFakeConn(func(frame []byte) (int, error) {
				retry := false
				once.Do(func() { close(first); retry = true })
				if retry {
					return 0, syscall.ENOBUFS
				}
				return len(frame), nil
			}), make(chan struct{})}
			var conn net.Conn = peer
			if mode == "paced" {
				conn = newShapedConn(peer, 4, &RateLimitConfig{RX: bucketCfg(1_000_000, 100)}, nil)
			}
			done := make(chan struct{})
			go func() { defer close(done); _ = sw.Accept(t.Context(), conn, types.QemuProtocol) }()
			defer func() { _ = conn.Close(); <-done }()
			<-peer.connected
			cfg := dualConfig()
			frame := ipv6Frame(mac(t, cfg.GatewayMac), header.EthernetBroadcastAddress, linkIPv6("2606:4700::1"), linkIPv6(cfg.IPv6.Plan.Guest.String()), header.UDPProtocolNumber, make([]byte, 8))
			pkt := stack.NewPacketBuffer(stack.PacketBufferOptions{Payload: buffer.MakeWithData(frame)})
			defer pkt.DecRef()
			sw.DeliverNetworkPacket(header.IPv6ProtocolNumber, pkt)
			select {
			case <-first:
			case <-time.After(forwardWindow):
				t.Fatal("first write not attempted")
			}
			waitDelivery(t, func() bool { peer.mu.Lock(); defer peer.mu.Unlock(); return len(probes) >= 2 || len(peer.written) > 0 })
			peer.mu.Lock()
			defer peer.mu.Unlock()
			if len(probes) != 2 || len(peer.written) > 0 {
				t.Fatalf("native retry crossed route loss: probes=%d written=%d", len(probes), len(peer.written))
			}
		})
	}
}
