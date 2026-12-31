package main

import (
	"context"
	"encoding/binary"
	"errors"
	"fmt"
	"io"
	"math"
	"math/bits"
	"net"
	"os"
	"sync"
	"sync/atomic"
	"syscall"
	"time"

	"github.com/sirupsen/logrus"
	"gvisor.dev/gvisor/pkg/tcpip"
)

// Per-box bandwidth shaping for the guest link.
//
// The whole guest data plane is one AF_UNIX connection: libkrun's virtio-net
// backend on one side, gvisor-tap-vsock's tap.Switch on the other. The bridge
// owns that net.Conn right up until it hands it to vn.AcceptQemu/AcceptVfkit,
// which makes it the one place a rate limit can sit that is per-box, applies to
// both directions, and cannot be switched off from inside the guest. Shaping
// here needs no libkrun change and no gvisor upgrade.
//
// Direction names follow Firecracker's net device and are relative to the box:
// TX is what the box sends (guest -> internet), RX is what reaches it
// (internet -> guest). Note RX corresponds to the switch's *Sent* counter,
// because "sent" there means sent to the guest.
//
// Shaping below IP means one budget per direction covers TCP, UDP, ICMP and ARP
// alike. There is no per-protocol accounting, and none is wanted.

// maxFrameBytes is the largest single frame the shaper must be able to pass: the
// IPv4 TotalLength ceiling (65535) plus a 14-byte Ethernet header.
//
// Bucket capacity is floored here. On the RX side a whole frame is charged at
// once, so a smaller bucket could starve a maximum-size frame forever — the same
// class of deadlock as firecracker-microvm/firecracker#259.
//
// It matters on TX too: tap.Switch reads through a bufio.Reader
// (pkg/tap/switch.go:234), and bufio hands a read straight to the underlying
// conn when the request is at least its own buffer size and that buffer is
// empty, so a large frame body does arrive as a single Read.
const maxFrameBytes = 65549

// maxOneTimeBurstBytes aligns with JS Number.MAX_SAFE_INTEGER (2^53 - 1),
// which fits in int64 and stays exact across JSON/SDK/REST boundaries.
const maxOneTimeBurstBytes int64 = (1 << 53) - 1

// ---------------------------------------------------------------------------
// configuration
// ---------------------------------------------------------------------------

// TokenBucketConfig is Firecracker's bucket shape: a capacity in bytes, the time
// to refill it, and an optional one-shot burst spent before the sustained rate
// applies and never refilled.
//
// Sustained rate is Size * 1000 / RefillTimeMs bytes per second.
type TokenBucketConfig struct {
	Size         int64 `json:"size"`
	RefillTimeMs int64 `json:"refill_time_ms"`
	OneTimeBurst int64 `json:"one_time_burst,omitempty"`
}

// RateLimitConfig carries per-direction bandwidth and packet-rate (PPS) token
// buckets plus Box-level connection admission limits. A nil or zero-valued
// field means unlimited, matching Firecracker, Kata and Cloud Hypervisor.
type RateLimitConfig struct {
	RX                   *TokenBucketConfig `json:"rx,omitempty"`
	TX                   *TokenBucketConfig `json:"tx,omitempty"`
	RXPackets            *TokenBucketConfig `json:"rx_packets,omitempty"`
	TXPackets            *TokenBucketConfig `json:"tx_packets,omitempty"`
	MaxActiveConnections int64              `json:"max_active_connections,omitempty"`
	MaxNewCPS            int64              `json:"max_new_cps,omitempty"`
	CPSBurst             int64              `json:"cps_burst,omitempty"`
}

func (t *TokenBucketConfig) unlimited() bool { return t == nil || t.Size == 0 }

func (t *TokenBucketConfig) refillNs() int64 { return t.RefillTimeMs * int64(time.Millisecond) }

// unitsPerSec is only used for sizing the RX queue; the buckets themselves work
// straight off the (Size, RefillTimeMs) pair to avoid a rounding step.
func (t *TokenBucketConfig) unitsPerSec() int64 { return t.Size * 1000 / t.RefillTimeMs }

func (t *TokenBucketConfig) bytesPerSec() int64 { return t.unitsPerSec() }

func (t *TokenBucketConfig) validate(dir string) error {
	if t == nil {
		return nil
	}
	if t.OneTimeBurst < 0 {
		return fmt.Errorf("rate_limit.%s.one_time_burst must not be negative (got %d)", dir, t.OneTimeBurst)
	}
	if t.OneTimeBurst > maxOneTimeBurstBytes {
		return fmt.Errorf("rate_limit.%s.one_time_burst must be at most %d (got %d)", dir, maxOneTimeBurstBytes, t.OneTimeBurst)
	}
	if t.Size == 0 {
		if t.OneTimeBurst > 0 {
			return fmt.Errorf("rate_limit.%s.one_time_burst requires a positive size (got %d)", dir, t.OneTimeBurst)
		}
		return nil
	}
	if t.Size < 0 {
		return fmt.Errorf("rate_limit.%s.size must not be negative (got %d)", dir, t.Size)
	}
	if t.RefillTimeMs <= 0 {
		return fmt.Errorf("rate_limit.%s.refill_time_ms must be positive (got %d)", dir, t.RefillTimeMs)
	}
	// refillNs() multiplies by 1e6 and runs before any of the guards in
	// refillLocked, so the bound has to live here. An hour is far beyond any
	// useful averaging window; the Rust core pins this to 100ms.
	if t.RefillTimeMs > 3_600_000 {
		return fmt.Errorf("rate_limit.%s.refill_time_ms must be at most 3600000 (got %d)", dir, t.RefillTimeMs)
	}
	// Guards bytesPerSec and the refill arithmetic below.
	if t.Size > (1<<62)/1000 {
		return fmt.Errorf("rate_limit.%s.size is too large (got %d)", dir, t.Size)
	}
	return nil
}

// Validate rejects a partial or nonsensical configuration outright rather than
// letting half of it take effect — the same all-or-nothing rule Firecracker and
// E2B apply.
func (c *RateLimitConfig) Validate() error {
	if c == nil {
		return nil
	}
	if err := c.RX.validate("rx"); err != nil {
		return err
	}
	if err := c.TX.validate("tx"); err != nil {
		return err
	}
	if err := c.RXPackets.validate("rx_packets"); err != nil {
		return err
	}
	if err := c.TXPackets.validate("tx_packets"); err != nil {
		return err
	}
	if c.MaxActiveConnections < 0 {
		return fmt.Errorf("rate_limit.max_active_connections must not be negative (got %d)", c.MaxActiveConnections)
	}
	if c.MaxActiveConnections > maxOneTimeBurstBytes {
		return fmt.Errorf("rate_limit.max_active_connections must be at most %d (got %d)", maxOneTimeBurstBytes, c.MaxActiveConnections)
	}
	if c.MaxNewCPS < 0 {
		return fmt.Errorf("rate_limit.max_new_cps must not be negative (got %d)", c.MaxNewCPS)
	}
	if c.MaxNewCPS > maxOneTimeBurstBytes {
		return fmt.Errorf("rate_limit.max_new_cps must be at most %d (got %d)", maxOneTimeBurstBytes, c.MaxNewCPS)
	}
	if c.CPSBurst < 0 {
		return fmt.Errorf("rate_limit.cps_burst must not be negative (got %d)", c.CPSBurst)
	}
	if c.CPSBurst > maxOneTimeBurstBytes {
		return fmt.Errorf("rate_limit.cps_burst must be at most %d (got %d)", maxOneTimeBurstBytes, c.CPSBurst)
	}
	if c.CPSBurst > 0 && c.MaxNewCPS == 0 {
		return fmt.Errorf("rate_limit.cps_burst requires a positive max_new_cps (got %d)", c.CPSBurst)
	}
	return nil
}

// unlimited reports whether guest-link bandwidth and PPS shaping are disabled.
// Connection-level limits (MaxActiveConnections / MaxNewCPS) are enforced in
// the transport forwarders and do not require wrapping the guest link conn.
func (c *RateLimitConfig) unlimited() bool {
	return c == nil || (c.RX.unlimited() && c.TX.unlimited() && c.RXPackets.unlimited() && c.TXPackets.unlimited())
}

// ---------------------------------------------------------------------------
// token bucket
// ---------------------------------------------------------------------------

// tokenBucket meters bytes against a configured rate.
//
// bytesPerRefill and refillNs are the configured rate pair and are never adjusted;
// capacity — the ceiling on accumulated tokens, i.e. the burst size — is floored
// separately at maxFrameBytes. Keeping the two apart matters: raising capacity
// to the floor while deriving the rate from it would silently speed the limit up
// for any box configured below 64 KiB of burst.
type tokenBucket struct {
	mu             sync.Mutex
	bytesPerRefill int64 // tokens gained per refillNs; with refillNs this is the rate
	refillNs       int64
	capacity       int64 // ceiling on tokens, i.e. the burst size
	tokens         int64 // may go negative: a debt the caller sleeps off
	oneTimeBurst   int64 // spent before tokens, never refilled
	lastRefill     time.Time
	now            func() time.Time
}

// mulDiv returns a*b/d computed in 128 bits, and whether the result fits in
// int64. All three inputs are non-negative here.
//
// The naive form overflows for buckets past a few tens of gigabytes per refill
// period, and a wrapped intermediate is worse than an error: it silently turns
// the limit off instead of failing. Sizes that large are accepted by Validate
// and can come from a hand-written bridge config, so the arithmetic is made
// exact rather than assumed to be in range.
func mulDiv(a, b, d int64) (int64, bool) {
	hi, lo := bits.Mul64(uint64(a), uint64(b))
	if hi >= uint64(d) { // quotient would not fit in 64 bits
		return 0, false
	}
	q, _ := bits.Div64(hi, lo, uint64(d))
	if q > uint64(math.MaxInt64) {
		return 0, false
	}
	return int64(q), true
}

// newTokenBucket constructs a token bucket with capacity floored at
// minCapacity (clamped to at least 1). Byte bandwidth buckets pass
// maxFrameBytes (65,549) so a maximum-size frame cannot starve; discrete
// limiters such as CPS buckets pass 1.
func newTokenBucket(cfg *TokenBucketConfig, minCapacity int64, now func() time.Time) *tokenBucket {
	return newTokenBucketWithCapacity(cfg.Size, cfg.refillNs(), cfg.Size, cfg.OneTimeBurst, minCapacity, now)
}

// newTokenBucketWithCapacity constructs a token bucket whose refillable
// capacity is set independently from its per-period refill rate (for example,
// a CPS bucket refilling 100 tokens/sec with a 64-token burst ceiling).
func newTokenBucketWithCapacity(
	ratePerRefill int64,
	refillNs int64,
	capacity int64,
	oneTimeBurst int64,
	minCapacity int64,
	now func() time.Time,
) *tokenBucket {
	if now == nil {
		now = time.Now
	}
	if minCapacity < 1 {
		minCapacity = 1
	}
	if capacity < minCapacity {
		capacity = minCapacity
	}
	return &tokenBucket{
		bytesPerRefill: ratePerRefill,
		refillNs:       refillNs,
		capacity:       capacity,
		tokens:         capacity,
		oneTimeBurst:   oneTimeBurst,
		lastRefill:     now(),
		now:            now,
	}
}

// tryTake attempts a non-blocking, non-overdraftable deduction of n tokens.
// After refilling from the clock, if fewer than n tokens are available it
// returns false without subtracting into debt.
func (b *tokenBucket) tryTake(n int64) bool {
	if n <= 0 {
		return true
	}
	b.mu.Lock()
	defer b.mu.Unlock()

	b.refillLocked()
	if b.tokens < n {
		return false
	}
	b.tokens -= n
	return true
}

// reserve refills from the clock, charges n bytes (letting the balance go
// negative) and reports how long the caller must wait for it to reach zero.
//
// It is pure policy: it never sleeps and never starts a goroutine, so the whole
// rate calculation is testable against an injected clock with exact equality
// rather than wall-clock tolerances.
func (b *tokenBucket) reserve(n int64) time.Duration {
	b.mu.Lock()
	defer b.mu.Unlock()

	b.refillLocked()

	if n > 0 {
		if b.oneTimeBurst > 0 {
			spend := n
			if spend > b.oneTimeBurst {
				spend = b.oneTimeBurst
			}
			b.oneTimeBurst -= spend
			n -= spend
		}
		b.tokens -= n
	}

	if b.tokens >= 0 {
		return 0
	}
	// Guarded like refillLocked: the deficit is normally one frame, but the
	// product is checked rather than assumed.
	wait, ok := mulDiv(-b.tokens, b.refillNs, b.bytesPerRefill)
	if !ok {
		return time.Duration(math.MaxInt64)
	}
	return time.Duration(wait)
}

// waitNonNegative reports the wait left on an existing deficit without charging
// anything. This is the TX form: charge after reading, sleep off the overshoot
// before the next read.
func (b *tokenBucket) waitNonNegative() time.Duration { return b.reserve(0) }

// refillLocked converts elapsed time into tokens.
//
// Every product here is guarded before it is evaluated rather than bounded by
// what Validate happens to accept. refillNs*capacity overflows int64 once the
// bucket passes ~92 GB per refill period, and a wrapped negative threshold makes
// the "has a full period passed" test always true — which refills the bucket on
// every call and silently stops the limit from applying at all.
//
// These guards cover the arithmetic in this function. refillNs() itself is a
// separate multiplication that happens earlier, so its input is bounded in
// Validate instead.
func (b *tokenBucket) refillLocked() {
	now := b.now()
	elapsed := now.Sub(b.lastRefill)
	if elapsed <= 0 {
		return
	}
	elapsedNs := elapsed.Nanoseconds()

	gained, ok := mulDiv(elapsedNs, b.bytesPerRefill, b.refillNs)
	if !ok || (b.tokens >= 0 && gained >= b.capacity-b.tokens) {
		// Clamp before adding to avoid overflow. A negative balance must
		// first repay its debt, even when gained exceeds one full bucket.
		b.tokens = b.capacity
		b.lastRefill = now
		return
	}
	if gained <= 0 {
		// Not a whole token yet. Leave `lastRefill` alone so repeated sub-token calls
		// do not discard the remainder.
		return
	}
	b.tokens += gained
	if b.tokens > b.capacity {
		b.tokens = b.capacity
	}
	// Advance `lastRefill` by exactly the time those tokens represent, keeping the
	// sub-token remainder for next time.
	usedNs, ok := mulDiv(gained, b.refillNs, b.bytesPerRefill)
	if !ok {
		b.lastRefill = now
		return
	}
	b.lastRefill = b.lastRefill.Add(time.Duration(usedNs))
}

// ---------------------------------------------------------------------------
// frame boundary tracking
// ---------------------------------------------------------------------------

// framer follows frame boundaries in a byte stream without reframing or
// buffering it. It answers one question: of these n bytes, how many were frame
// body rather than length prefix.
//
// It exists so the buckets charge pure frame bytes, matching both the switch's
// own counters (pkg/tap/switch.go:152,167 charge pkt.Size(); :291 charges
// len(buf), neither including the prefix) and Firecracker/gVisor, which meter
// below any transport framing. Charging raw socket bytes instead would bill
// Linux four extra bytes per frame and macOS none: 0.26% on a 1514-byte frame,
// but 5.7% on a stream of 66-byte ACKs, and inconsistent across platforms
// either way.
//
// prefixLen comes from the caller and is never assumed: gvisor-tap-vsock's
// pkg/tap/protocols.go uses four big-endian bytes for qemu, two little-endian
// for hyperkit, and no prefix at all for the datagram protocols.
type framer struct {
	prefixLen     int     // length-prefix bytes per frame: 4 for qemu, 2 for hyperkit, 0 for datagram
	prefixGot     int     // prefix bytes collected so far for the current frame
	prefixBuf     [4]byte // the partial prefix, decoded once prefixGot == prefixLen
	bodyRemaining int     // body bytes still to come for the current frame
}

func (f *framer) consume(b []byte) (frameBytes, frames int) {
	if len(b) == 0 {
		return 0, 0
	}
	// Datagram protocols carry no prefix: one read is exactly one frame.
	if f.prefixLen == 0 {
		return len(b), 1
	}

	i := 0
	for i < len(b) {
		if f.bodyRemaining == 0 {
			need := f.prefixLen - f.prefixGot
			n := len(b) - i
			if n > need {
				n = need
			}
			copy(f.prefixBuf[f.prefixGot:], b[i:i+n])
			f.prefixGot += n
			i += n
			if f.prefixGot == f.prefixLen {
				f.bodyRemaining = f.decodeLen()
				f.prefixGot = 0
				if f.bodyRemaining == 0 {
					frames++
				}
			}
			continue
		}
		n := len(b) - i
		if n > f.bodyRemaining {
			n = f.bodyRemaining
		}
		f.bodyRemaining -= n
		frameBytes += n
		i += n
		if f.bodyRemaining == 0 {
			frames++
		}
	}
	return frameBytes, frames
}

// decodeLen mirrors pkg/tap/protocols.go exactly: qemu writes a big-endian
// uint32, hyperkit a little-endian uint16.
func (f *framer) decodeLen() int {
	if f.prefixLen == 2 {
		return int(binary.LittleEndian.Uint16(f.prefixBuf[:2]))
	}
	return int(binary.BigEndian.Uint32(f.prefixBuf[:4]))
}

// ---------------------------------------------------------------------------
// counters
// ---------------------------------------------------------------------------

// shaperStats holds cumulative per-box shaping counters updated atomically on
// the guest link data plane and read by GET /stats and gvproxy_get_stats.
//
// TxThrottledNs and RxThrottledNs record estimated throttle wait time in
// nanoseconds computed from the token-bucket deficit at each throttle event
// (not actual wall-clock sleep duration, which may end earlier on deadline or
// connection close).
type shaperStats struct {
	txThrottledEvents    atomic.Int64
	txThrottledNs        atomic.Int64
	rxThrottledEvents    atomic.Int64
	rxThrottledNs        atomic.Int64
	rxDroppedFrames      atomic.Int64
	rxDroppedBytes       atomic.Int64
	rxDeliveredBytes     atomic.Int64
	activeTcpConnections atomic.Int64
	activeUdpFlows       atomic.Int64
	connRejectedActive   atomic.Int64
	connRejectedCps      atomic.Int64
}

// shaperSnapshot is the JSON-serialized form emitted under the "Shaper" key of
// GET /stats and gvproxy_get_stats.
type shaperSnapshot struct {
	TxThrottledEvents    int64 `json:"TxThrottledEvents"`
	TxThrottledNs        int64 `json:"TxThrottledNs"`
	RxThrottledEvents    int64 `json:"RxThrottledEvents"`
	RxThrottledNs        int64 `json:"RxThrottledNs"`
	RxDroppedFrames      int64 `json:"RxDroppedFrames"`
	RxDroppedBytes       int64 `json:"RxDroppedBytes"`
	RxDeliveredBytes     int64 `json:"RxDeliveredBytes"`
	ActiveTcpConnections int64 `json:"ActiveTcpConnections"`
	ActiveUdpFlows       int64 `json:"ActiveUdpFlows"`
	ConnRejectedActive   int64 `json:"ConnRejectedActive"`
	ConnRejectedCps      int64 `json:"ConnRejectedCps"`
}

func (s *shaperStats) snapshot() shaperSnapshot {
	return shaperSnapshot{
		TxThrottledEvents:    s.txThrottledEvents.Load(),
		TxThrottledNs:        s.txThrottledNs.Load(),
		RxThrottledEvents:    s.rxThrottledEvents.Load(),
		RxThrottledNs:        s.rxThrottledNs.Load(),
		RxDroppedFrames:      s.rxDroppedFrames.Load(),
		RxDroppedBytes:       s.rxDroppedBytes.Load(),
		RxDeliveredBytes:     s.rxDeliveredBytes.Load(),
		ActiveTcpConnections: s.activeTcpConnections.Load(),
		ActiveUdpFlows:       s.activeUdpFlows.Load(),
		ConnRejectedActive:   s.connRejectedActive.Load(),
		ConnRejectedCps:      s.connRejectedCps.Load(),
	}
}

// ---------------------------------------------------------------------------
// shaped connection
// ---------------------------------------------------------------------------

// shapedConn wraps the guest link and meters both directions. The two sides
// use different mechanisms because of how tap.Switch drives them: Read (TX) may
// block, so it sleeps off the bucket debt in place; Write (RX) must never block
// or fail, so it queues and a pacer goroutine delivers at the configured rate.
type shapedConn struct {
	probes  probeClock
	writeMu sync.Mutex
	net.Conn

	// Nil when that dimension is unlimited; a direction with neither byte nor
	// packet bucket passes through untouched.
	txTokenBucket  *tokenBucket // guest -> internet bytes, charged in Read
	rxTokenBucket  *tokenBucket // internet -> guest bytes, charged in pace
	txPacketBucket *tokenBucket // guest -> internet frames, charged in Read
	rxPacketBucket *tokenBucket // internet -> guest frames, charged in pace

	// Tracks frame boundaries on the read side so TX is charged for frame bytes
	// only, not the length prefix. Its state is advanced by Read alone, and
	// tap.Switch reads from a single goroutine, so it needs no lock; the pacer
	// only consults the immutable prefixLen.
	framer framer

	// RX queue between Write and the pacer goroutine. Bounded both by frame
	// count (the channel capacity) and by bytes (maxQueueBytes); a frame that
	// would exceed either is dropped and counted rather than blocking Write.
	queue         chan queuedFrame
	nativeQueue   func() chan queuedFrame
	queueFrames   atomic.Int64
	queueBytes    atomic.Int64 // bytes currently queued
	maxQueueBytes int64

	// Mirror of the read deadline set on Conn, so the TX token wait in Read can
	// honor it too. readDeadlineChanged is closed and replaced on every update
	// to wake a waiter without restarting its token wait.
	readDeadlineMu      sync.Mutex
	readDeadline        time.Time
	readDeadlineChanged chan struct{}

	stop      chan struct{} // closed once by Close; every wait in the shaper selects on it
	closeOnce sync.Once
	stats     *shaperStats
}

// wrapConn is the single place a connection becomes shaped; main.go and the test
// harness both go through it so the two cannot drift.
//
// An unlimited configuration returns the connection untouched, so a box with no
// limit pays nothing, not even an interface indirection.
func wrapConn(conn net.Conn, prefixLen int, cfg *RateLimitConfig) net.Conn {
	return wrapConnWithStats(conn, prefixLen, cfg, nil)
}

func wrapConnWithStats(conn net.Conn, prefixLen int, cfg *RateLimitConfig, stats *shaperStats) net.Conn {
	if cfg.unlimited() {
		return conn
	}
	return newShapedConnWithStats(conn, prefixLen, cfg, nil, stats)
}

func newShapedConn(conn net.Conn, prefixLen int, cfg *RateLimitConfig, now func() time.Time) *shapedConn {
	return newShapedConnWithStats(conn, prefixLen, cfg, now, nil)
}

func newShapedConnWithStats(conn net.Conn, prefixLen int, cfg *RateLimitConfig, now func() time.Time, stats *shaperStats) *shapedConn {
	if stats == nil {
		stats = new(shaperStats)
	}
	c := &shapedConn{
		Conn:                conn,
		framer:              framer{prefixLen: prefixLen},
		stop:                make(chan struct{}),
		readDeadlineChanged: make(chan struct{}),
		stats:               stats,
	}
	if !cfg.TX.unlimited() {
		c.txTokenBucket = newTokenBucket(cfg.TX, maxFrameBytes, now)
	}
	if !cfg.TXPackets.unlimited() {
		c.txPacketBucket = newTokenBucket(cfg.TXPackets, 1, now)
	}
	if !cfg.RX.unlimited() {
		c.rxTokenBucket = newTokenBucket(cfg.RX, maxFrameBytes, now)
	}
	if !cfg.RXPackets.unlimited() {
		c.rxPacketBucket = newTokenBucket(cfg.RXPackets, 1, now)
	}
	if c.rxShaped() {
		queueBytes, queueFrames := queueBounds(cfg.RX, cfg.RXPackets)
		c.maxQueueBytes = queueBytes
		c.queue = make(chan queuedFrame, queueFrames)
		go c.pace(c.queue)
		// Only a managed native route needs a second pacer. Both share one
		// frame and byte budget, token buckets (byte + PPS) and physical writer.
		c.nativeQueue = sync.OnceValue(func() chan queuedFrame {
			q := make(chan queuedFrame, queueFrames)
			go c.pace(q)
			return q
		})
	}
	return c
}

func (c *shapedConn) txShaped() bool {
	return c.txTokenBucket != nil || c.txPacketBucket != nil
}

func (c *shapedConn) rxShaped() bool {
	return c.rxTokenBucket != nil || c.rxPacketBucket != nil
}

// queueBounds sizes the RX queue from the configured byte and/or packet rate:
// one hundred milliseconds of buffering, the same time constant the byte bucket
// refill uses.
//
// The byte floor is two maximum frames, and that is a capacity requirement, not
// a latency target: a queue that cannot hold one maximum-size frame would drop
// it unconditionally, so the floor is what makes a full-size frame deliverable
// at any rate (including PPS-only configurations where rxBytes is nil).
//
// It does cost latency at low rates — 2*maxFrameBytes is ~1s of standing queue
// at 1 Mbit/s and ~16s at 64 kbit/s, so a slow box trades round-trip time for
// the ability to carry large frames at all. A larger floor would be worse (eight
// frames is ~4s at 1 Mbit/s) but no floor is not an option. Active queue
// management (CoDel) is the principled fix for the latency half and is out of
// scope here.
func queueBounds(rxBytes, rxPackets *TokenBucketConfig) (queueBytes int64, queueFrames int) {
	const (
		minQueueBytes  int64 = 2 * maxFrameBytes
		maxQueueBytes  int64 = 4 << 20
		minQueueFrames int64 = 16
		maxQueueFrames int64 = 4096
	)
	clampFrames := func(frames int64) int {
		if frames < minQueueFrames {
			frames = minQueueFrames
		}
		if frames > maxQueueFrames {
			frames = maxQueueFrames
		}
		return int(frames)
	}
	clampBytes := func(bytes int64) int64 {
		if bytes < minQueueBytes {
			bytes = minQueueBytes
		}
		if bytes > maxQueueBytes {
			bytes = maxQueueBytes
		}
		return bytes
	}

	hasBytes := !rxBytes.unlimited()
	hasPackets := !rxPackets.unlimited()
	switch {
	case hasBytes && hasPackets:
		queueBytes = clampBytes(rxBytes.unitsPerSec() / 10)
		byteFrames := clampFrames(queueBytes / 1514)
		ppsFrames := clampFrames(rxPackets.unitsPerSec() / 10)
		queueFrames = byteFrames
		if ppsFrames < queueFrames {
			queueFrames = ppsFrames
		}
	case hasBytes:
		queueBytes = clampBytes(rxBytes.unitsPerSec() / 10)
		queueFrames = clampFrames(queueBytes / 1514)
	case hasPackets:
		queueFrames = clampFrames(rxPackets.unitsPerSec() / 10)
		queueBytes = clampBytes(int64(queueFrames) * 1514)
	default:
		queueBytes = minQueueBytes
		queueFrames = int(minQueueFrames)
	}
	return queueBytes, queueFrames
}

// sleep waits for d, or reports false if the connection was closed first. Every
// wait in the shaper goes through here: a bare time.Sleep would strand Read or
// the pacer for a full refill window after Close.
func (c *shapedConn) sleep(d time.Duration) bool {
	if d <= 0 {
		return true
	}
	t := time.NewTimer(d)
	defer t.Stop()
	select {
	case <-c.stop:
		return false
	case <-t.C:
		return true
	}
}

// SetReadDeadline covers both the underlying read and the TX token wait.
// Serialize forwarding and notification so concurrent setters cannot leave
// the wrapper and the underlying connection with different read deadlines.
func (c *shapedConn) SetReadDeadline(t time.Time) error {
	c.readDeadlineMu.Lock()
	defer c.readDeadlineMu.Unlock()
	if err := c.Conn.SetReadDeadline(t); err != nil {
		return err
	}
	c.setReadDeadlineLocked(t)
	return nil
}

func (c *shapedConn) SetDeadline(t time.Time) error {
	c.readDeadlineMu.Lock()
	defer c.readDeadlineMu.Unlock()
	if err := c.Conn.SetDeadline(t); err != nil {
		return err
	}
	c.setReadDeadlineLocked(t)
	return nil
}

func (c *shapedConn) setReadDeadlineLocked(t time.Time) {
	c.readDeadline = t
	close(c.readDeadlineChanged)
	c.readDeadlineChanged = make(chan struct{})
}

// txWaitDuration returns max(byteWait, ppsWait) across the configured TX
// buckets. Taking the maximum (never the sum) is exact because both buckets
// refill concurrently against the same clock.
func (c *shapedConn) txWaitDuration() time.Duration {
	var d time.Duration
	if c.txTokenBucket != nil {
		d = c.txTokenBucket.waitNonNegative()
	}
	if c.txPacketBucket != nil {
		if dp := c.txPacketBucket.waitNonNegative(); dp > d {
			d = dp
		}
	}
	return d
}

func (c *shapedConn) waitForTX() error {
	d := c.txWaitDuration()
	if d <= 0 {
		return nil
	}
	c.stats.txThrottledEvents.Add(1)
	c.stats.txThrottledNs.Add(int64(d))

	// Deadline updates wake the waiter without restarting the token wait.
	readyAt := time.Now().Add(d)
	timer := time.NewTimer(d)
	defer timer.Stop()
	for {
		select {
		case <-c.stop:
			return net.ErrClosed
		default:
		}
		c.readDeadlineMu.Lock()
		deadline, changed := c.readDeadline, c.readDeadlineChanged
		c.readDeadlineMu.Unlock()

		now := time.Now()
		wait := readyAt.Sub(now)
		if !deadline.IsZero() {
			remaining := deadline.Sub(now)
			if remaining <= 0 {
				return &net.OpError{Op: "read", Err: os.ErrDeadlineExceeded}
			}
			if remaining < wait {
				wait = remaining
			}
		}
		if wait <= 0 {
			return nil
		}
		timer.Reset(wait)
		select {
		case <-c.stop:
			return net.ErrClosed
		case <-changed:
		case <-timer.C:
		}
	}
}

// Read shapes TX, what the box sends, against both the byte and PPS buckets.
//
// The charge happens after the read, not before, so there is no need to guess
// how many bytes or frames the read will return: the balances simply go
// negative and the next call sleeps off max(byteWait, ppsWait). On the byte
// axis that overshoot is bounded by one Read buffer; on the PPS axis it is
// bounded by the frames coalesced into a single Read call (single-batch read
// over-delivery boundary), whose full deficit is repaid before the next Read
// begins. RX is charged up front, so it could starve on a frame larger than
// the byte bucket — that is what the maxFrameBytes capacity floor in
// newTokenBucket prevents, and it is the only guard against that deadlock class.
//
// Not reading is itself the backpressure: the AF_UNIX receive buffer fills, and
// on Linux libkrun's unixstream backend then sees EAGAIN, defers the frame and
// stops draining the virtio tx queue, so the guest's own TCP backs off. The
// macOS unixgram backend has no equivalent mechanism and its behaviour under a
// full receive buffer is unverified — do not assume it backpressures.
func (c *shapedConn) Read(p []byte) (int, error) {
	if c.txShaped() {
		if err := c.waitForTX(); err != nil {
			return 0, err
		}
	}
	n, err := c.Conn.Read(p)
	if n > 0 && c.txShaped() {
		frameBytes, frames := c.framer.consume(p[:n])
		if c.txTokenBucket != nil {
			c.txTokenBucket.reserve(int64(frameBytes))
		}
		if c.txPacketBucket != nil && frames > 0 {
			c.txPacketBucket.reserve(int64(frames))
		}
	}
	return n, err
}

// One pacer owns the probes. Enqueue can race an active sample, so its
// timestamp includes the part of that sample already spent waiting.
type probeClock struct {
	mu      sync.Mutex
	elapsed time.Duration
	started time.Time
}

func (c *probeClock) stamp() time.Duration {
	c.mu.Lock()
	defer c.mu.Unlock()
	if !c.started.IsZero() {
		return c.elapsed + time.Since(c.started)
	}
	return c.elapsed
}

func (c *probeClock) check(frame queuedFrame) (time.Time, bool) {
	if frame.probe == nil {
		return time.Time{}, true
	}
	c.mu.Lock()
	remaining := cloudScopeTimeout - (c.elapsed - frame.stamp)
	if remaining <= 0 {
		c.mu.Unlock()
		return time.Time{}, false
	}
	c.started = time.Now()
	deadline := c.started.Add(remaining)
	c.mu.Unlock()

	ctx, cancel := context.WithDeadline(context.Background(), deadline)
	ok := frame.probe(ctx)
	cancel()
	c.mu.Lock()
	c.elapsed += time.Since(c.started)
	c.started = time.Time{}
	c.mu.Unlock()
	return deadline, ok && time.Now().Before(deadline)
}

var errSealedUDPFrame = errors.New("UDP reply belongs to a sealed generation")

type queuedFrame struct {
	generation *udpLinkGeneration
	data       []byte
	admit      func() bool
	probe      func(context.Context) bool
	stamp      time.Duration
}

// Write shapes RX, what reaches the box, by queueing rather than blocking.
//
// Two upstream facts make queue-and-drop the only legal strategy here:
//
//   - tap.Switch.txPkt holds both writeLock and connLock across the whole
//     conn.Write call (pkg/tap/switch.go:119-124), so blocking here wedges the
//     entire switch, Accept and disconnect included.
//   - tap.Switch.txBuf treats any error other than ENOBUFS as fatal and calls
//     e.disconnect (pkg/tap/switch.go:186), tearing down the VM's connection, so
//     returning an error here would kill networking outright.
//
// Cannot block, cannot fail: a full queue must drop and count.
//
// The frame must be copied. switch.go:126 hands over pkt.ToView().AsSlice(), and
// rxBuf releases the packet as soon as tx returns; on the datagram path txBuf
// does not reallocate (its append runs only for stream protocols, :173-177), so
// the slice is gvisor-owned and may be recycled the moment this returns.
// Queueing it uncopied would be a use-after-free-shaped race. Allocating per
// frame is fine without a pool: the queue is bounded and drains at the
// configured rate, so churn is capped by the limit the user asked for.
func (c *shapedConn) Write(p []byte) (int, error) {
	return c.WriteChecked(p, nil, nil)
}

func (c *shapedConn) Paced() bool { return c.rxShaped() }

// WriteChecked preserves admission through pacing and zero-byte retries.
func (c *shapedConn) WriteChecked(p []byte, admit func() bool, probe func(context.Context) bool) (int, error) {
	return c.WriteOwned(p, nil, admit, probe)
}

// WriteGuestFrame accepts the optional packet owner from the tap writer. Keep
// the generation beside the queued bytes so the pacer never has to infer it
// from addresses or ports that may be reused after reconciliation.
func (c *shapedConn) WriteGuestFrame(p []byte, owner tcpip.PacketOwner) (int, error) {
	return c.WriteOwned(p, owner, nil, nil)
}
func (c *shapedConn) WriteOwned(p []byte, owner tcpip.PacketOwner, admit func() bool, probe func(context.Context) bool) (int, error) {
	generation, _ := owner.(*udpLinkGeneration)
	if !c.rxShaped() {
		n, err := c.deliverFrame(queuedFrame{data: p, generation: generation})
		if errors.Is(err, errSealedUDPFrame) {
			return len(p), nil
		}
		return n, err
	}
	if generation != nil && generation.isSealed() {
		c.dropped(int64(len(p)))
		return len(p), nil
	}

	size := int64(len(p))
	if c.queueFrames.Add(1) > int64(cap(c.queue)) {
		c.queueFrames.Add(-1)
		c.dropped(size)
		return len(p), nil
	}
	if c.queueBytes.Add(size) > c.maxQueueBytes {
		c.queueBytes.Add(-size)
		c.queueFrames.Add(-1)
		c.dropped(size)
		return len(p), nil
	}

	frame := make([]byte, len(p))
	copy(frame, p)

	queued := queuedFrame{generation: generation, data: frame, admit: admit, probe: probe}
	queue := c.queue
	if probe != nil {
		queued.stamp = c.probes.stamp()
		queue = c.nativeQueue()
	}
	// The shared frame reservation guarantees one free channel slot.
	queue <- queued
	return len(p), nil
}

func (c *shapedConn) dropped(size int64) {
	c.stats.rxDroppedFrames.Add(1)
	c.stats.rxDroppedBytes.Add(size)
}

func (c *shapedConn) dequeue(frame []byte) {
	c.queueBytes.Add(-int64(len(frame)))
	c.queueFrames.Add(-1)
}

// pace drains the RX queue at the configured rate.
func (c *shapedConn) pace(queue <-chan queuedFrame) {
	for {
		select {
		case <-c.stop:
			c.drain(queue)
			return
		case queued := <-queue:
			frame := queued.data
			c.dequeue(frame)

			// The frame arrives whole, so the only adjustment needed is to
			// leave the length prefix out of the charge.
			charge := int64(len(frame))
			if charge > int64(c.framer.prefixLen) {
				charge -= int64(c.framer.prefixLen)
			}
			// Charge both byte and PPS buckets up front and sleep max(dByte, dPps)
			// once, never sequentially, because both buckets refill concurrently.
			var d time.Duration
			if c.rxTokenBucket != nil {
				d = c.rxTokenBucket.reserve(charge)
			}
			if c.rxPacketBucket != nil {
				if dp := c.rxPacketBucket.reserve(1); dp > d {
					d = dp
				}
			}
			if d > 0 {
				c.stats.rxThrottledEvents.Add(1)
				c.stats.rxThrottledNs.Add(int64(d))
				if !c.sleep(d) {
					c.drain(queue)
					return
				}
			}
			if !c.writeFrame(queued, charge) {
				return
			}
		}
	}
}

func (c *shapedConn) deliverFrame(frame queuedFrame) (int, error) {
	generation := frame.generation
	if generation == nil {
		return c.Conn.Write(frame.data)
	}
	if !generation.admit() {
		return 0, errSealedUDPFrame
	}
	n, err := c.Conn.Write(frame.data)
	complete := n == len(frame.data) && err == nil
	retryable := n == 0 && errors.Is(err, syscall.ENOBUFS)
	uncertain := !complete && !retryable
	if uncertain {
		_ = c.Conn.Close()
		if err == nil {
			err = io.ErrShortWrite
		}
	}
	generation.finish(uncertain)
	return n, err
}

// writeFrame reports whether the pacer should keep running.
func (c *shapedConn) writeFrame(frame queuedFrame, charge int64) bool {
	for {
		expires, ok := c.probes.check(frame)
		if !ok {
			c.dropped(int64(len(frame.data)))
			return true
		}
		c.writeMu.Lock()
		// A stalled device write can outlast a successful route probe.
		if (frame.admit != nil && !frame.admit()) || (!expires.IsZero() && !time.Now().Before(expires)) {
			c.writeMu.Unlock()
			c.dropped(int64(len(frame.data)))
			return true
		}
		n, err := c.deliverFrame(frame)
		c.writeMu.Unlock()
		if errors.Is(err, errSealedUDPFrame) {
			c.dropped(int64(len(frame.data)))
			return true
		}
		if err != nil || n != len(frame.data) {
			if n == 0 && errors.Is(err, syscall.ENOBUFS) {
				// The same retry upstream performs (gvisor-tap-vsock#367), but
				// paced: a bare continue spins a core while the buffer drains.
				if !c.sleep(200 * time.Microsecond) {
					return false
				}
				continue
			}
			// Closing the inner conn makes rxStream's ReadFull fail, which
			// returns Switch.Accept and lets the library run its own deferred
			// disconnect. Reaching into the switch from here is neither possible
			// (disconnect is unexported) nor desirable.
			_ = c.Conn.Close()
			return false
		}
		c.stats.rxDeliveredBytes.Add(charge)
		return true
	}
}

func (c *shapedConn) drain(queue <-chan queuedFrame) {
	for {
		select {
		case queued := <-queue:
			frame := queued.data
			c.dequeue(frame)
			c.dropped(int64(len(frame)))
		default:
			return
		}
	}
}

// Close must never wait for the pacer.
//
// tap.Switch.txBuf calls e.disconnect while txPkt already holds writeLock and
// connLock (pkg/tap/switch.go:119-124, :186), and disconnect closes the
// connection (:202); Accept's deferred cleanup reaches the same call under
// connLock (:92-96). So this runs with the switch's global write lock held. If
// it joined a pacer that happened to be blocked in Conn.Write on a full socket
// buffer, the entire switch would deadlock behind that lock.
//
// Closing the inner conn is what actually unblocks an in-flight pacer write,
// with net.ErrClosed; the pacer then observes stop, discards the queue and exits
// on its own.
func (c *shapedConn) Close() error {
	var err error
	c.closeOnce.Do(func() {
		close(c.stop)
		err = c.Conn.Close()

		// Log final cumulative counters at close in addition to /stats polling.
		s := c.stats.snapshot()
		logrus.WithFields(logrus.Fields{
			"tx_throttled_events": s.TxThrottledEvents,
			"tx_throttled_ms":     s.TxThrottledNs / int64(time.Millisecond),
			"rx_throttled_events": s.RxThrottledEvents,
			"rx_throttled_ms":     s.RxThrottledNs / int64(time.Millisecond),
			"rx_delivered_bytes":  s.RxDeliveredBytes,
			"rx_dropped_frames":   s.RxDroppedFrames,
			"rx_dropped_bytes":    s.RxDroppedBytes,
			"rx_queue_bytes":      c.queueBytes.Load(),
		}).Debug("shaped conn closed")
	})
	return err
}
