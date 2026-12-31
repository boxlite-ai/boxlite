package main

// forked_network.go — Install BoxLite's filtered transport handlers on an
// existing VirtualNetwork.
//
// virtualnetwork.New() registers upstream's unfiltered TCP and UDP forwarders
// (gvisor-tap-vsock services.go:27-30). installOutboundHandlers replaces both
// from one place, so a transport cannot be quietly left on the unfiltered
// default — that gap is what made allow_net a TCP-only control.
//
// stack.SetTransportProtocolHandler() is a public gVisor API.
// The only use of reflect+unsafe is to access VirtualNetwork's private
// `stack` field. This is guarded by forked_network_test.go.

import (
	"context"
	"fmt"
	"net"
	"reflect"
	"sync"
	"sync/atomic"
	"time"
	"unsafe"

	"github.com/containers/gvisor-tap-vsock/pkg/types"
	"github.com/containers/gvisor-tap-vsock/pkg/virtualnetwork"
	logrus "github.com/sirupsen/logrus"
	"gvisor.dev/gvisor/pkg/tcpip"
	"gvisor.dev/gvisor/pkg/tcpip/stack"
	"gvisor.dev/gvisor/pkg/tcpip/transport/tcp"
	"gvisor.dev/gvisor/pkg/tcpip/transport/udp"
)

type connProtocol uint8

const (
	connProtoTCP connProtocol = iota
	connProtoUDP
)

// connController enforces unified Box-level active connection concurrency and
// new-connection-rate (CPS) limits across all TCP and UDP paths for one
// gvproxy instance.
//
// Admission uses ONE unified active counter (never separate TCP/UDP counters)
// plus ONE non-overdraftable CPS token bucket. Per-protocol active counters on
// shaperStats are observability-only.
type connController struct {
	maxActive int64
	active    atomic.Int64
	cps       *tokenBucket
	stats     *shaperStats
}

func newConnController(cfg *RateLimitConfig, stats *shaperStats, now func() time.Time) *connController {
	if stats == nil {
		stats = new(shaperStats)
	}
	ctrl := &connController{stats: stats}
	if cfg == nil {
		return ctrl
	}
	if cfg.MaxActiveConnections > 0 {
		ctrl.maxActive = cfg.MaxActiveConnections
	}
	if cfg.MaxNewCPS > 0 {
		burst := cfg.CPSBurst
		if burst <= 0 {
			burst = cfg.MaxNewCPS
		}
		ctrl.cps = newTokenBucketWithCapacity(cfg.MaxNewCPS, int64(time.Second), burst, 0, 1, now)
	}
	return ctrl
}

// admit checks Box-level connection admission in strict §5.2 order:
//  1. Acquire a unified active slot against maxActive (atomic CAS).
//     On deny -> increment ConnRejectedActive and reject.
//  2. Deduct 1 CPS token via non-overdraftable tryTake(1).
//     On deny -> immediately release the active slot, increment
//     ConnRejectedCps, and reject.
//
// On accept, returns an idempotent release function that decrements both the
// unified active slot and the observability-only protocol gauge exactly once.
func (c *connController) admit(proto connProtocol) (func(), bool) {
	if c == nil {
		return func() {}, true
	}
	if !c.tryAcquireActive() {
		c.stats.connRejectedActive.Add(1)
		return nil, false
	}
	if c.cps != nil && !c.cps.tryTake(1) {
		c.active.Add(-1)
		c.stats.connRejectedCps.Add(1)
		return nil, false
	}
	c.addProtoActive(proto, 1)
	var released atomic.Bool
	return func() {
		if released.CompareAndSwap(false, true) {
			c.addProtoActive(proto, -1)
			c.active.Add(-1)
		}
	}, true
}

func (c *connController) tryAcquireActive() bool {
	if c.maxActive <= 0 {
		c.active.Add(1)
		return true
	}
	for {
		cur := c.active.Load()
		if cur >= c.maxActive {
			return false
		}
		if c.active.CompareAndSwap(cur, cur+1) {
			return true
		}
	}
}

func (c *connController) addProtoActive(proto connProtocol, delta int64) {
	switch proto {
	case connProtoTCP:
		c.stats.activeTcpConnections.Add(delta)
	case connProtoUDP:
		c.stats.activeUdpFlows.Add(delta)
	}
}

func (c *connController) activeCount() int64 {
	if c == nil {
		return 0
	}
	return c.active.Load()
}

// installOutboundHandlers installs stable snapshot-aware handlers and the
// global mode gate before guest traffic starts.
//
// A returned error must be fatal to box creation: the handlers left in place
// are upstream's, which forward every destination.
func installOutboundHandlers(
	ctx context.Context,
	s *stack.Stack,
	config *types.Configuration,
	ec2MetadataAccess bool,
	snapshot snapshotSource,
	ca *BoxCA,
	secretMatcher *SecretHostMatcher,
	connCtrl *connController,
) error {
	// One NAT table and one lock shared by both transports, matching
	// upstream's addServices (services.go:23-30).
	nat := natTable(config)
	var natLock sync.Mutex

	tcpFwd := TCPWithFilter(s, nat, &natLock, ec2MetadataAccess, snapshot, ca, secretMatcher, connCtrl)
	s.SetTransportProtocolHandler(tcp.ProtocolNumber, tcpFwd.HandlePacket)
	logrus.Info("allowNet TCP: handler overridden with SNI-inspecting forwarder")

	s.SetTransportProtocolHandler(udp.ProtocolNumber, UDPWithFilter(ctx, s, nat, &natLock, snapshot, connCtrl))
	logrus.Info("allowNet UDP: handler overridden with allowlist-checking forwarder")

	return installOutboundModeGate(s, snapshot)
}

// stackOf reaches VirtualNetwork's unexported gVisor stack, the only handle
// that allows replacing transport handlers after construction.
func stackOf(vn *virtualnetwork.VirtualNetwork) (*stack.Stack, error) {
	v := reflect.ValueOf(vn).Elem()
	stackField := v.FieldByName("stack")
	if !stackField.IsValid() {
		return nil, fmt.Errorf("VirtualNetwork has no 'stack' field (gvisor-tap-vsock API changed?)")
	}

	// #nosec G103 — accessing private field to override transport handlers
	return (*stack.Stack)(unsafe.Pointer(stackField.Pointer())), nil
}

// natTable rebuilds gvproxy's address translation map (same logic as upstream
// parseNATTable in services.go).
func natTable(config *types.Configuration) map[tcpip.Address]tcpip.Address {
	nat := make(map[tcpip.Address]tcpip.Address)
	for source, destination := range config.NAT {
		nat[tcpip.AddrFrom4Slice(net.ParseIP(source).To4())] =
			tcpip.AddrFrom4Slice(net.ParseIP(destination).To4())
	}
	return nat
}
