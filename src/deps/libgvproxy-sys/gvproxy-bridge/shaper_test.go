package main

import (
	"bytes"
	"context"
	"encoding/binary"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math/bits"
	"net"
	"os"
	"sync"
	"sync/atomic"
	"syscall"
	"testing"
	"time"
)

// A shaper can only ever be too slow, never too fast: CI load, GC pauses and
// scheduler noise all push measured throughput down, never up. So no test here
// asserts a two-sided band. Where the failure mode is "did not limit at all" we
// assert the floor; where it is "let too much through" we assert the ceiling;
// never both on the same measurement.
//
// Almost everything below avoids the clock entirely instead, by driving
// tokenBucket through an injected `now` and asserting exact durations.
// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------
type fakeClock struct {
	mu sync.Mutex
	t  time.Time
}

func newFakeClock() *fakeClock {
	return &fakeClock{t: time.Date(2026, 1, 1, 0, 0, 0, 0, time.UTC)}
}

func (c *fakeClock) now() time.Time {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.t
}

func (c *fakeClock) advance(d time.Duration) {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.t = c.t.Add(d)
}

// fakeConn is a net.Conn whose Write behaviour each test dictates. net.Pipe
// cannot stand in for it: a pipe never returns ENOBUFS, and its synchronous
// Write cannot be made to block independently of a reader.
type fakeConn struct {
	net.Conn
	writeFn   func(p []byte) (int, error)
	closed    atomic.Bool
	closeOnce sync.Once
	closeCh   chan struct{}
	mu        sync.Mutex
	written   [][]byte
}

func newFakeConn(writeFn func(p []byte) (int, error)) *fakeConn {
	return &fakeConn{writeFn: writeFn, closeCh: make(chan struct{})}
}

func (f *fakeConn) Write(p []byte) (int, error) {
	if f.writeFn != nil {
		n, err := f.writeFn(p)
		if err == nil {
			f.mu.Lock()
			f.written = append(f.written, append([]byte(nil), p...))
			f.mu.Unlock()
		}
		return n, err
	}
	f.mu.Lock()
	f.written = append(f.written, append([]byte(nil), p...))
	f.mu.Unlock()
	return len(p), nil
}

func (f *fakeConn) Read(p []byte) (int, error) { <-f.closeCh; return 0, io.EOF }

func (f *fakeConn) Close() error {
	f.closeOnce.Do(func() {
		f.closed.Store(true)
		close(f.closeCh)
	})
	return nil
}

func (f *fakeConn) frames() [][]byte {
	f.mu.Lock()
	defer f.mu.Unlock()
	return append([][]byte(nil), f.written...)
}

// qemuFrame prefixes a body with the 4-byte big-endian length tap.Switch uses
// for the qemu protocol.
func qemuFrame(body []byte) []byte {
	out := make([]byte, 4+len(body))
	binary.BigEndian.PutUint32(out[:4], uint32(len(body)))
	copy(out[4:], body)
	return out
}

func bucketCfg(size, refillMs int64) *TokenBucketConfig {
	return &TokenBucketConfig{Size: size, RefillTimeMs: refillMs}
}

// ---------------------------------------------------------------------------
// tier 1: token bucket against an injected clock, exact equality
// ---------------------------------------------------------------------------
func TestBucketReserveReturnsExactDeficitWait(t *testing.T) {
	clk := newFakeClock()
	// Capacity is floored to maxFrameBytes, but the rate must stay the
	// configured one: 100000 B per 1000 ms.
	b := newTokenBucket(bucketCfg(100000, 1000), maxFrameBytes, clk.now)
	if got := b.reserve(b.capacity); got != 0 {
		t.Fatalf("draining a full bucket should not wait, got %v", got)
	}
	// 50000 bytes of deficit at 100000 B/s is exactly 500ms.
	if got := b.reserve(50000); got != 500*time.Millisecond {
		t.Fatalf("reserve wait = %v, want 500ms", got)
	}
	clk.advance(500 * time.Millisecond)
	if got := b.waitNonNegative(); got != 0 {
		t.Fatalf("after sleeping off the deficit the wait should be 0, got %v", got)
	}
}

// The capacity floor must not become a rate increase. A box configured well
// below maxFrameBytes still gets its configured bytes per second; only its
// burst is raised.
func TestBucketCapacityFloorDoesNotChangeTheRate(t *testing.T) {
	clk := newFakeClock()
	b := newTokenBucket(bucketCfg(1000, 1000), maxFrameBytes, clk.now) // 1000 B/s
	if b.capacity != maxFrameBytes {
		t.Fatalf("capacity = %d, want it floored to %d", b.capacity, maxFrameBytes)
	}
	b.reserve(b.capacity) // drain
	// 2000 bytes at the configured 1000 B/s is 2s — not 2000/65550 s, which is
	// what deriving the rate from the floored capacity would have produced.
	if got := b.reserve(2000); got != 2*time.Second {
		t.Fatalf("reserve wait = %v, want 2s (rate must come from the config, not the floor)", got)
	}
}

func TestBucketOneTimeBurstIsSpentFirstAndNeverRefilled(t *testing.T) {
	clk := newFakeClock()
	cfg := bucketCfg(1000, 1000)
	cfg.OneTimeBurst = 5000
	b := newTokenBucket(cfg, maxFrameBytes, clk.now)
	// The burst absorbs the charge, leaving the sustained tokens untouched.
	before := b.tokens
	if got := b.reserve(5000); got != 0 {
		t.Fatalf("one-time burst should absorb the charge, got wait %v", got)
	}
	if b.tokens != before {
		t.Fatalf("sustained tokens = %d, want them untouched at %d", b.tokens, before)
	}
	if b.oneTimeBurst != 0 {
		t.Fatalf("one-time burst = %d, want it fully spent", b.oneTimeBurst)
	}
	// Refilling never restores it.
	clk.advance(time.Hour)
	b.reserve(0)
	if b.oneTimeBurst != 0 {
		t.Fatalf("one-time burst = %d after refill, want it to stay spent", b.oneTimeBurst)
	}
}

func TestBucketRefillClampsAtCapacity(t *testing.T) {
	clk := newFakeClock()
	b := newTokenBucket(bucketCfg(100000, 1000), maxFrameBytes, clk.now)
	b.reserve(b.capacity)
	clk.advance(10 * time.Second) // ten refill periods
	b.reserve(0)
	if b.tokens != b.capacity {
		t.Fatalf("tokens = %d after a long idle, want them clamped to capacity %d", b.tokens, b.capacity)
	}
}

// Sub-token calls must not discard the elapsed remainder, or a fast caller
// could starve the bucket forever.
func TestBucketKeepsSubTokenRemainder(t *testing.T) {
	clk := newFakeClock()
	b := newTokenBucket(bucketCfg(1000, 1000), maxFrameBytes, clk.now) // 1 token per ms
	b.reserve(b.capacity)
	for i := 0; i < 100; i++ {
		clk.advance(100 * time.Microsecond) // a tenth of a token each
		b.reserve(0)
	}
	// 100 * 100us = 10ms of accrual = 10 tokens.
	if b.tokens != 10 {
		t.Fatalf("tokens = %d, want 10 (sub-token remainders must accumulate)", b.tokens)
	}
}

func TestRateLimitConfigValidateRejectsBadInput(t *testing.T) {
	for name, cfg := range map[string]*RateLimitConfig{
		"zero refill":          {TX: &TokenBucketConfig{Size: 1000, RefillTimeMs: 0}},
		"negative refill":      {TX: &TokenBucketConfig{Size: 1000, RefillTimeMs: -1}},
		"negative burst":       {RX: &TokenBucketConfig{Size: 1000, RefillTimeMs: 100, OneTimeBurst: -1}},
		"burst exceeds 2^53-1": {TX: &TokenBucketConfig{Size: 1000, RefillTimeMs: 100, OneTimeBurst: maxOneTimeBurstBytes + 1}},
		"burst with zero size": {RX: &TokenBucketConfig{Size: 0, RefillTimeMs: 100, OneTimeBurst: 4096}},
		"size overflow":        {RX: &TokenBucketConfig{Size: 1 << 62, RefillTimeMs: 100}},
		// refillNs() multiplies by 1e6 before any guard in refillLocked runs,
		// so an unbounded period wraps there instead.
		"refill overflow":         {TX: &TokenBucketConfig{Size: 1000, RefillTimeMs: 1 << 40}},
		"tx_packets zero refill":  {TXPackets: &TokenBucketConfig{Size: 15_000, RefillTimeMs: 0}},
		"rx_packets negative":     {RXPackets: &TokenBucketConfig{Size: -1, RefillTimeMs: 1000}},
		"tx_packets size too big": {TXPackets: &TokenBucketConfig{Size: (1<<62)/1000 + 1, RefillTimeMs: 1000}},
		"rx_packets burst no sz":  {RXPackets: &TokenBucketConfig{Size: 0, RefillTimeMs: 1000, OneTimeBurst: 10}},
	} {
		if err := cfg.Validate(); err == nil {
			t.Errorf("%s: Validate() = nil, want an error", name)
		}
	}
	// Unlimited in either shape and max-safe-integer burst are valid.
	for name, cfg := range map[string]*RateLimitConfig{
		"nil config":     nil,
		"both nil":       {},
		"zero size":      {TX: &TokenBucketConfig{Size: 0}, TXPackets: &TokenBucketConfig{Size: 0}},
		"one direction":  {TX: bucketCfg(1000, 100)},
		"max safe burst": {TX: &TokenBucketConfig{Size: 1000, RefillTimeMs: 100, OneTimeBurst: maxOneTimeBurstBytes}},
		"pps only":       {TXPackets: bucketCfg(15_000, 1000), RXPackets: bucketCfg(25_000, 1000)},
		"max pps size":   {TXPackets: bucketCfg((1<<62)/1000, 1000), RXPackets: bucketCfg((1<<62)/1000, 1000)},
	} {
		if err := cfg.Validate(); err != nil {
			t.Errorf("%s: Validate() = %v, want nil", name, err)
		}
	}
}

func TestBucketMinCapacityParameterization(t *testing.T) {
	t.Run("minCapacity=1 allows discrete 1-token CPS capacity", func(t *testing.T) {
		clk := newFakeClock()
		b := newTokenBucket(bucketCfg(10, 1000), 1, clk.now)
		if b.capacity != 10 {
			t.Fatalf("capacity = %d, want 10 (configured size above minCapacity=1)", b.capacity)
		}
		if got := b.reserve(10); got != 0 {
			t.Fatalf("draining 10 tokens should not wait, got %v", got)
		}
		if got := b.reserve(1); got != 100*time.Millisecond {
			t.Fatalf("1-token deficit at 10/s wait = %v, want 100ms", got)
		}
	})

	t.Run("minCapacity=1 clamps sub-1 floor to 1", func(t *testing.T) {
		clk := newFakeClock()
		b := newTokenBucket(bucketCfg(1, 1000), 0, clk.now)
		if b.capacity != 1 {
			t.Fatalf("capacity = %d, want 1", b.capacity)
		}
	})

	t.Run("minCapacity=maxFrameBytes floors small byte buckets to 65549", func(t *testing.T) {
		clk := newFakeClock()
		b := newTokenBucket(bucketCfg(10, 1000), maxFrameBytes, clk.now)
		if b.capacity != maxFrameBytes {
			t.Fatalf("capacity = %d, want %d", b.capacity, maxFrameBytes)
		}
	})

	t.Run("one-time burst works with minCapacity=1", func(t *testing.T) {
		clk := newFakeClock()
		cfg := &TokenBucketConfig{Size: 5, RefillTimeMs: 1000, OneTimeBurst: 3}
		b := newTokenBucket(cfg, 1, clk.now)
		if b.capacity != 5 {
			t.Fatalf("capacity = %d, want 5", b.capacity)
		}
		// 3 one-time burst + 5 initial capacity = 8 tokens without waiting.
		if got := b.reserve(8); got != 0 {
			t.Fatalf("burst + initial capacity wait = %v, want 0", got)
		}
		if got := b.reserve(5); got != time.Second {
			t.Fatalf("deficit wait after burst spent = %v, want 1s", got)
		}
	})
}

// ---------------------------------------------------------------------------
// tier 2: framer, pure and exhaustive
// ---------------------------------------------------------------------------
// Splitting the same stream at every possible offset is the highest-value test
// here: the accounting must not depend on how the reads happen to land.
func TestFramerConsumeSplitAtEveryOffset(t *testing.T) {
	bodies := [][]byte{
		bytes.Repeat([]byte{0xAA}, 60),
		bytes.Repeat([]byte{0xBB}, 1514),
		bytes.Repeat([]byte{0xCC}, 65549),
	}
	var stream []byte
	wantBytes := 0
	for _, b := range bodies {
		stream = append(stream, qemuFrame(b)...)
		wantBytes += len(b)
	}
	for split := 1; split < len(stream); split++ {
		f := &framer{prefixLen: 4}
		gotBytes, gotFrames := 0, 0
		for i := 0; i < len(stream); i += split {
			end := i + split
			if end > len(stream) {
				end = len(stream)
			}
			fb, fr := f.consume(stream[i:end])
			gotBytes += fb
			gotFrames += fr
		}
		if gotBytes != wantBytes {
			t.Fatalf("split %d: frameBytes = %d, want %d", split, gotBytes, wantBytes)
		}
		if gotFrames != len(bodies) {
			t.Fatalf("split %d: frames = %d, want %d", split, gotFrames, len(bodies))
		}
	}
}

// The whole point of the framer: length prefixes are not billed. Charging raw
// socket bytes would bill 4 extra per frame on Linux and none on macOS.
func TestFramerExcludesTheLengthPrefixFromTheCharge(t *testing.T) {
	body := bytes.Repeat([]byte{0x01}, 66) // a bare TCP ACK
	f := &framer{prefixLen: 4}
	frameBytes, frames := f.consume(qemuFrame(body))
	if frameBytes != len(body) {
		t.Fatalf("frameBytes = %d, want %d (the 4-byte prefix must not be charged)", frameBytes, len(body))
	}
	if frames != 1 {
		t.Fatalf("frames = %d, want 1", frames)
	}
}

func TestFramerZeroHeaderIsPassthrough(t *testing.T) {
	f := &framer{prefixLen: 0}
	buf := bytes.Repeat([]byte{0x02}, 1500)
	frameBytes, frames := f.consume(buf)
	if frameBytes != len(buf) || frames != 1 {
		t.Fatalf("consume = (%d, %d), want (%d, 1)", frameBytes, frames, len(buf))
	}
}

// prefixLen is a parameter, not a constant: hyperkit uses a 2-byte little-endian
// prefix. A hardcoded 4 would decode garbage here.
func TestFramerHandlesHyperkitTwoByteHeader(t *testing.T) {
	body := bytes.Repeat([]byte{0x03}, 300)
	frame := make([]byte, 2+len(body))
	binary.LittleEndian.PutUint16(frame[:2], uint16(len(body)))
	copy(frame[2:], body)
	f := &framer{prefixLen: 2}
	frameBytes, frames := f.consume(frame)
	if frameBytes != len(body) || frames != 1 {
		t.Fatalf("consume = (%d, %d), want (%d, 1)", frameBytes, frames, len(body))
	}
}

// ---------------------------------------------------------------------------
// tier 3: shapedConn invariants
// ---------------------------------------------------------------------------
func TestUnlimitedConfigReturnsUnwrappedConn(t *testing.T) {
	c := newFakeConn(nil)
	for name, cfg := range map[string]*RateLimitConfig{
		"nil":       nil,
		"empty":     {},
		"zero size": {TX: &TokenBucketConfig{Size: 0}, RX: &TokenBucketConfig{Size: 0}},
	} {
		if got := wrapConn(c, 4, cfg); got != net.Conn(c) {
			t.Errorf("%s: wrapConn returned a wrapper, want the conn untouched", name)
		}
	}
}

// Guards pkg/tap/switch.go:119-124 (txPkt holds writeLock and connLock across
// the write) and :186 (any non-ENOBUFS error disconnects the VM). Write must
// therefore never block and never fail, whatever the inner conn does.
func TestRxWriteNeverBlocksAndNeverErrors(t *testing.T) {
	blocked := make(chan struct{})
	inner := newFakeConn(func(p []byte) (int, error) {
		<-blocked // never returns for the duration of the test
		return len(p), nil
	})
	defer close(blocked)
	cfg := &RateLimitConfig{RX: bucketCfg(1_000_000, 100)}
	c := newShapedConn(inner, 4, cfg, nil)
	defer c.Close()
	frame := qemuFrame(bytes.Repeat([]byte{0x04}, 1500))
	done := make(chan struct{})
	go func() {
		defer close(done)
		for i := 0; i < 10000; i++ {
			n, err := c.Write(frame)
			if err != nil {
				t.Errorf("Write returned error %v; txBuf would disconnect the VM", err)
				return
			}
			if n != len(frame) {
				t.Errorf("Write returned n = %d, want %d", n, len(frame))
				return
			}
		}
	}()
	select {
	case <-done:
	case <-time.After(5 * time.Second):
		t.Fatal("10000 writes did not complete; Write must never block")
	}
}

// The regression test for the deadlock described on Close: closing runs with the
// switch's writeLock held, so it must not wait for a pacer that may be parked
// inside Conn.Write.
func TestCloseDoesNotBlockWhilePacerIsWriting(t *testing.T) {
	var inner *fakeConn
	inner = newFakeConn(func(p []byte) (int, error) {
		<-inner.closeCh // unblocks only when the conn is closed
		return 0, net.ErrClosed
	})
	cfg := &RateLimitConfig{RX: bucketCfg(1_000_000, 100)}
	c := newShapedConn(inner, 4, cfg, nil)
	if _, err := c.Write(qemuFrame(bytes.Repeat([]byte{0x05}, 1500))); err != nil {
		t.Fatalf("Write: %v", err)
	}
	// Give the pacer a moment to pick the frame up and park in Write.
	time.Sleep(50 * time.Millisecond)
	done := make(chan struct{})
	go func() { _ = c.Close(); close(done) }()
	select {
	case <-done:
	case <-time.After(2 * time.Second):
		t.Fatal("Close blocked on the pacer; with the switch's writeLock held this deadlocks every TX path")
	}
}

func TestRxQueueFullDropsAndCounts(t *testing.T) {
	blocked := make(chan struct{})
	inner := newFakeConn(func(p []byte) (int, error) {
		<-blocked
		return len(p), nil
	})
	defer close(blocked)
	// Smallest queue the bounds allow: 2 * maxFrameBytes, 16 frames.
	cfg := &RateLimitConfig{RX: bucketCfg(1000, 1000)}
	c := newShapedConn(inner, 4, cfg, nil)
	defer c.Close()
	frame := qemuFrame(bytes.Repeat([]byte{0x06}, 1500))
	for i := 0; i < 200; i++ {
		if _, err := c.Write(frame); err != nil {
			t.Fatalf("Write: %v", err)
		}
	}
	got := c.stats.snapshot()
	if got.RxDroppedFrames == 0 {
		t.Fatal("no frames dropped; a bounded queue must shed load once full")
	}
	if got.RxDroppedBytes == 0 {
		t.Fatal("dropped bytes not counted")
	}
}

func TestRxPacerRetriesOnENOBUFS(t *testing.T) {
	var attempts atomic.Int64
	inner := newFakeConn(func(p []byte) (int, error) {
		if attempts.Add(1) <= 3 {
			return 0, syscall.ENOBUFS
		}
		return len(p), nil
	})
	cfg := &RateLimitConfig{RX: bucketCfg(1_000_000, 100)}
	c := newShapedConn(inner, 4, cfg, nil)
	defer c.Close()
	body := bytes.Repeat([]byte{0x07}, 1500)
	frame := qemuFrame(body)
	if _, err := c.Write(frame); err != nil {
		t.Fatalf("Write: %v", err)
	}
	deadline := time.After(2 * time.Second)
	for {
		if written := inner.frames(); len(written) == 1 {
			if !bytes.Equal(written[0], frame) {
				t.Fatal("frame was altered across the ENOBUFS retries")
			}
			break
		}
		select {
		case <-deadline:
			t.Fatalf("frame never delivered after ENOBUFS; attempts = %d", attempts.Load())
		default:
			time.Sleep(5 * time.Millisecond)
		}
	}
	if attempts.Load() < 4 {
		t.Fatalf("attempts = %d, want the write retried past the ENOBUFS runs", attempts.Load())
	}
}

func TestRxPacerClosesConnOnOtherWriteError(t *testing.T) {
	inner := newFakeConn(func(p []byte) (int, error) { return 0, io.ErrClosedPipe })
	cfg := &RateLimitConfig{RX: bucketCfg(1_000_000, 100)}
	c := newShapedConn(inner, 4, cfg, nil)
	defer c.Close()
	if _, err := c.Write(qemuFrame(bytes.Repeat([]byte{0x08}, 1500))); err != nil {
		t.Fatalf("Write: %v", err)
	}
	deadline := time.After(2 * time.Second)
	for !inner.closed.Load() {
		select {
		case <-deadline:
			t.Fatal("pacer did not close the inner conn; rxStream would never unwind and the switch would leak the connection")
		default:
			time.Sleep(5 * time.Millisecond)
		}
	}
}

func TestFramesSurviveShapingIntactAndInOrder(t *testing.T) {
	inner := newFakeConn(nil)
	cfg := &RateLimitConfig{RX: bucketCfg(100_000_000, 100)} // generous
	c := newShapedConn(inner, 4, cfg, nil)
	defer c.Close()
	const count = 100
	want := make([][]byte, count)
	for i := 0; i < count; i++ {
		body := bytes.Repeat([]byte{byte(i)}, 100+i)
		want[i] = qemuFrame(body)
		if _, err := c.Write(want[i]); err != nil {
			t.Fatalf("Write %d: %v", i, err)
		}
	}
	deadline := time.After(5 * time.Second)
	for len(inner.frames()) < count {
		select {
		case <-deadline:
			t.Fatalf("only %d of %d frames delivered", len(inner.frames()), count)
		default:
			time.Sleep(5 * time.Millisecond)
		}
	}
	got := inner.frames()
	for i := range want {
		if !bytes.Equal(got[i], want[i]) {
			t.Fatalf("frame %d differs; the shaper must not reframe or reorder", i)
		}
	}
}

// Debt lasts longer than the test timeout, so a missed deadline wakeup fails
// before tokens could become available on their own.
const (
	deadlineTestQEMUHeaderBytes       = 4
	deadlineTestBucketBytes     int64 = 1000
	deadlineTestRefillPeriod          = time.Second
	deadlineTestTXDebtWait            = 30 * time.Second
	deadlineTestTXDebtBytes           = deadlineTestBucketBytes * int64(deadlineTestTXDebtWait/deadlineTestRefillPeriod)
	deadlineTestWaitTimeout           = 2 * time.Second
	deadlineTestExpiredOffset         = -time.Second
)

// Keep the bucket clock frozen so deadline updates cannot repay or hide debt.
// The clock notification synchronizes with Read entering the TX throttle.
func newTXDebtConn(t *testing.T) (*shapedConn, <-chan struct{}) {
	t.Helper()
	inner, peer := net.Pipe()
	clock := newFakeClock()
	cfg := &RateLimitConfig{TX: bucketCfg(deadlineTestBucketBytes, deadlineTestRefillPeriod.Milliseconds())}
	c := newShapedConn(inner, deadlineTestQEMUHeaderBytes, cfg, clock.now)
	c.txTokenBucket.reserve(c.txTokenBucket.capacity + deadlineTestTXDebtBytes)
	started := make(chan struct{}, 1)
	c.txTokenBucket.now = func() time.Time {
		select {
		case started <- struct{}{}:
		default:
		}
		return clock.now()
	}
	t.Cleanup(func() { _ = c.Close(); _ = peer.Close() })
	return c, started
}

func startTXRead(t *testing.T, c *shapedConn, started <-chan struct{}) <-chan error {
	t.Helper()
	result := make(chan error, 1)
	done := make(chan struct{})
	go func() {
		defer close(done)
		var buf [1]byte
		n, err := c.Read(buf[:])
		if n != 0 {
			err = fmt.Errorf("Read returned %d bytes while TX was in debt", n)
		}
		result <- err
	}()
	t.Cleanup(func() {
		_ = c.Close()
		select {
		case <-done:
		case <-time.After(deadlineTestWaitTimeout):
			t.Error("TX Read did not exit after Close")
		}
	})
	select {
	case <-started:
	case <-time.After(deadlineTestWaitTimeout):
		t.Fatal("Read did not enter the TX throttle")
	}
	return result
}

func TestTxReadDeadlineInterruptsThrottle(t *testing.T) {
	const deadlineDelay = 50 * time.Millisecond

	for _, method := range []string{"SetReadDeadline", "SetDeadline"} {
		for _, preset := range []bool{false, true} {
			for _, offset := range []time.Duration{deadlineTestExpiredOffset, deadlineDelay} {
				t.Run(fmt.Sprintf("%s/preset=%t/offset=%s", method, preset, offset), func(t *testing.T) {
					t.Parallel()
					c, started := newTXDebtConn(t)
					setDeadline := c.SetReadDeadline
					if method == "SetDeadline" {
						setDeadline = c.SetDeadline
					}
					set := func() {
						if err := setDeadline(time.Now().Add(offset)); err != nil {
							t.Fatal(err)
						}
					}
					if preset {
						set()
					}
					result := startTXRead(t, c, started)
					if !preset {
						set()
					}
					select {
					case err := <-result:
						var timeout net.Error
						if !errors.Is(err, os.ErrDeadlineExceeded) || !errors.As(err, &timeout) || !timeout.Timeout() {
							t.Fatalf("Read error = %v, want a deadline timeout", err)
						}
					case <-time.After(deadlineTestWaitTimeout):
						t.Fatalf("read deadline did not interrupt TX throttle (%s debt)", deadlineTestTXDebtWait)
					}
					c.txTokenBucket.mu.Lock()
					tokens := c.txTokenBucket.tokens
					c.txTokenBucket.mu.Unlock()
					if tokens != -deadlineTestTXDebtBytes {
						t.Fatalf("deadline changed TX debt: tokens = %d, want %d", tokens, -deadlineTestTXDebtBytes)
					}
				})
			}
		}
	}
}

func TestTxReadDeadlineCanBeExtendedOrCleared(t *testing.T) {
	const (
		initialDeadlineDelay      = 500 * time.Millisecond
		extendedDeadlineDelay     = time.Minute
		deadlineObservationMargin = 50 * time.Millisecond
	)

	for _, method := range []string{"SetReadDeadline", "SetDeadline"} {
		for _, clear := range []bool{false, true} {
			t.Run(fmt.Sprintf("%s/clear=%t", method, clear), func(t *testing.T) {
				t.Parallel()
				c, started := newTXDebtConn(t)
				setDeadline := c.SetReadDeadline
				if method == "SetDeadline" {
					setDeadline = c.SetDeadline
				}
				deadline := time.Now().Add(initialDeadlineDelay)
				if err := setDeadline(deadline); err != nil {
					t.Fatal(err)
				}
				result := startTXRead(t, c, started)
				updated := time.Now().Add(extendedDeadlineDelay)
				if clear {
					updated = time.Time{}
				}
				if err := setDeadline(updated); err != nil {
					t.Fatal(err)
				}
				select {
				case err := <-result:
					t.Fatalf("Read returned after deadline update: %v", err)
				case <-time.After(time.Until(deadline) + deadlineObservationMargin):
				}
				_ = c.Close()
				select {
				case err := <-result:
					if !errors.Is(err, net.ErrClosed) {
						t.Fatalf("Read error = %v, want net.ErrClosed", err)
					}
				case <-time.After(deadlineTestWaitTimeout):
					t.Fatal("Close did not interrupt TX throttle")
				}
			})
		}
	}
}

func TestShapedConnDeadlineSettersPreserveUnderlyingErrors(t *testing.T) {
	const observationWindow = 100 * time.Millisecond

	for _, method := range []string{"SetReadDeadline", "SetDeadline"} {
		t.Run(method, func(t *testing.T) {
			t.Parallel()
			c, started := newTXDebtConn(t)
			_ = c.Conn.Close()
			setDeadline := c.SetReadDeadline
			if method == "SetDeadline" {
				setDeadline = c.SetDeadline
			}
			if err := setDeadline(time.Now().Add(deadlineTestExpiredOffset)); !errors.Is(err, io.ErrClosedPipe) {
				t.Fatalf("deadline setter error = %v, want io.ErrClosedPipe", err)
			}
			result := startTXRead(t, c, started)
			select {
			case err := <-result:
				t.Fatalf("failed setter changed the TX deadline: %v", err)
			case <-time.After(observationWindow):
			}
		})
	}
}

func TestShapedConnSetDeadlineAlsoSetsWriteDeadline(t *testing.T) {
	c, _ := newTXDebtConn(t)
	if err := c.SetDeadline(time.Now().Add(deadlineTestExpiredOffset)); err != nil {
		t.Fatal(err)
	}
	if _, err := c.Write([]byte{1}); !errors.Is(err, os.ErrDeadlineExceeded) {
		t.Fatalf("Write error = %v, want a deadline timeout", err)
	}
}

func TestShapedConnReadDeadlineDoesNotStopRXPacer(t *testing.T) {
	const payloadBytes = 100

	inner, peer := net.Pipe()
	cfg := &RateLimitConfig{RX: bucketCfg(deadlineTestBucketBytes, deadlineTestRefillPeriod.Milliseconds())}
	c := newShapedConn(inner, deadlineTestQEMUHeaderBytes, cfg, newFakeClock().now)
	defer c.Close()
	defer peer.Close()
	c.rxTokenBucket.reserve(c.rxTokenBucket.capacity)
	if err := c.SetReadDeadline(time.Now().Add(deadlineTestExpiredOffset)); err != nil {
		t.Fatal(err)
	}
	if err := peer.SetReadDeadline(time.Now().Add(deadlineTestWaitTimeout)); err != nil {
		t.Fatal(err)
	}
	frame := qemuFrame(bytes.Repeat([]byte{1}, payloadBytes))
	if _, err := c.Write(frame); err != nil {
		t.Fatal(err)
	}
	got := make([]byte, len(frame))
	if _, err := io.ReadFull(peer, got); err != nil {
		t.Fatalf("RX pacer stopped at read deadline: %v", err)
	}
	if !bytes.Equal(got, frame) {
		t.Fatal("RX frame changed")
	}
}

// TX shaping: assert the floor only. Load can only make this slower.
func TestTxShapingTakesAtLeastTheConfiguredTime(t *testing.T) {
	const rate = 64 * 1024 // bytes/sec
	const total = 256 * 1024
	server, client := net.Pipe()
	go func() {
		buf := bytes.Repeat([]byte{0x09}, 4096)
		for sent := 0; sent < total; sent += len(buf) {
			if _, err := server.Write(buf); err != nil {
				return
			}
		}
	}()
	defer server.Close()
	cfg := &RateLimitConfig{TX: bucketCfg(rate, 1000)}
	c := newShapedConn(client, 0, cfg, nil)
	defer c.Close()
	start := time.Now()
	buf := make([]byte, 4096)
	for read := 0; read < total; {
		n, err := c.Read(buf)
		if err != nil {
			t.Fatalf("Read: %v", err)
		}
		read += n
	}
	elapsed := time.Since(start)
	// Lower bound only. total/rate is 4s, minus a full bucket of free burst
	// (~1s), minus the final read: deficit charging bills after the fact, so
	// the last chunk's cost is never slept off. That puts the true minimum
	// near 2.94s. Floor the assertion below it — the failure this guards is
	// "not shaped at all", which would land near zero, so a wide margin costs
	// nothing and load can only push the measurement up.
	if min := 2500 * time.Millisecond; elapsed < min {
		t.Fatalf("elapsed = %v, want at least %v — TX was not shaped", elapsed, min)
	}
}

func TestQueueBoundsFloorFitsAMaximumFrame(t *testing.T) {
	// 1 Mbit/s. The floor is a capacity requirement — the queue must hold a
	// maximum-size frame or such a frame could never be enqueued — and at this
	// rate it is roughly a second of standing queue, which is the cost of that
	// guarantee rather than something the floor avoids.
	queueBytes, queueFrames := queueBounds(bucketCfg(125_000, 1000), nil)
	if queueBytes < maxFrameBytes {
		t.Fatalf("queueBytes = %d, must hold at least one %d-byte frame", queueBytes, maxFrameBytes)
	}
	if queueBytes != 2*maxFrameBytes {
		t.Fatalf("queueBytes = %d, want the %d floor", queueBytes, 2*maxFrameBytes)
	}
	if queueFrames < 16 {
		t.Fatalf("queueFrames = %d, want at least 16", queueFrames)
	}
	// A fast link gets one refill period of buffering, capped at 4MiB.
	queueBytes, _ = queueBounds(bucketCfg(12_500_000, 1000), nil) // 100 Mbit/s
	if want := int64(1_250_000); queueBytes != want {
		t.Fatalf("queueBytes = %d, want %d (100ms of buffering)", queueBytes, want)
	}
	queueBytes, _ = queueBounds(bucketCfg(1_250_000_000, 1000), nil) // 10 Gbit/s
	if want := int64(4 << 20); queueBytes != want {
		t.Fatalf("queueBytes = %d, want it capped at %d", queueBytes, want)
	}
	// PPS-only sizing: 100ms of packets clamped to [16, 4096], bytes floored at 2*maxFrameBytes and capped at 4MiB.
	queueBytes, queueFrames = queueBounds(nil, bucketCfg(5, 1000))
	if queueFrames != 16 || queueBytes != 2*maxFrameBytes {
		t.Fatalf("low PPS-only bounds = (%d, %d), want (%d, 16)", queueBytes, queueFrames, 2*maxFrameBytes)
	}
	queueBytes, queueFrames = queueBounds(nil, bucketCfg(25_000, 1000))
	if queueFrames != 2500 || queueBytes != 2500*1514 {
		t.Fatalf("25k PPS-only bounds = (%d, %d), want (%d, 2500)", queueBytes, queueFrames, 2500*1514)
	}
	queueBytes, queueFrames = queueBounds(nil, bucketCfg((1<<62)/1000, 1000))
	if queueFrames != 4096 || queueBytes != 4<<20 {
		t.Fatalf("huge PPS-only bounds = (%d, %d), want (%d, 4096)", queueBytes, queueFrames, 4<<20)
	}
	// Combined byte + PPS caps queueFrames to the tighter bound without shrinking byte headroom.
	queueBytes, queueFrames = queueBounds(bucketCfg(25_000_000, 1000), bucketCfg(200, 1000))
	if queueBytes != 2_500_000 || queueFrames != 20 {
		t.Fatalf("combined bounds = (%d, %d), want (2500000, 20)", queueBytes, queueFrames)
	}
}

// End-to-end on the real switch: with a limit configured, wrapConn sits in the
// data path gvproxy_create builds, and ordinary forwarding must still work.
// This is an integration check, not a rate check — the pacing and drop
// behaviour is covered deterministically above.
func TestShapedConnDoesNotBreakForwarding(t *testing.T) {
	cfg := testGvproxyConfig()
	cfg.RateLimit = &RateLimitConfig{
		TX: bucketCfg(10_000_000, 1000),
		RX: bucketCfg(10_000_000, 1000),
	}
	tap := startNetworkWith(t, cfg)

	conn, port := listenUDP(t)
	defer conn.Close()

	payload := []byte("shaped-but-still-forwarded")
	tap.send(t, udpFrame(t, cfg.HostIP, port, payload))

	buf := make([]byte, 1024)
	if err := conn.SetReadDeadline(time.Now().Add(forwardWindow)); err != nil {
		t.Fatalf("SetReadDeadline: %v", err)
	}
	n, _, err := conn.ReadFrom(buf)
	if err != nil {
		t.Fatalf("shaped conn broke UDP forwarding: %v", err)
	}
	if got := string(buf[:n]); got != string(payload) {
		t.Fatalf("payload = %q, want %q", got, payload)
	}
}

// A bucket large enough that refillNs*capacity overflows int64 must still meter.
// Before the guards in refillLocked the wrapped product made the "a full period
// has passed" test always true, so every call refilled the bucket completely and
// the cap stopped applying — silently, with no error anywhere.
func TestBucketDoesNotOverflowOnHugeCapacity(t *testing.T) {
	clk := newFakeClock()
	// 1e12 bytes per 100ms: refillNs(1e8) * capacity(1e12) is ~1e20, well past
	// int64. Validate accepts sizes far larger still.
	const size = 1_000_000_000_000
	b := newTokenBucket(bucketCfg(size, 100), maxFrameBytes, clk.now)

	// Confirm the premise precisely: the true product does not fit in int64, so
	// the old threshold was computed from a wrapped value. (1e20 wraps to a
	// positive number here, which is exactly why a sign check would miss it.)
	if hi, _ := bits.Mul64(uint64(b.refillNs), uint64(b.capacity)); hi == 0 {
		t.Fatalf("test no longer exercises the overflow: refillNs*capacity fits in 64 bits")
	}

	// Drain, then let a fraction of a period pass. A correct bucket is still in
	// deficit; an overflowing one has silently refilled to full.
	b.reserve(b.capacity)
	clk.advance(10 * time.Millisecond) // a tenth of the refill period
	b.reserve(0)

	if b.tokens == b.capacity {
		t.Fatal("bucket refilled to capacity after a tenth of a period; the limit is not being applied")
	}
	if want := int64(size / 10); b.tokens != want {
		t.Fatalf("tokens = %d, want %d (one tenth of a period's accrual)", b.tokens, want)
	}
}

// The deficit-to-wait conversion carries the same product and the same risk.
func TestBucketReserveDoesNotOverflowOnHugeDeficit(t *testing.T) {
	clk := newFakeClock()
	b := newTokenBucket(bucketCfg(1_000_000_000_000, 100), maxFrameBytes, clk.now)

	b.reserve(b.capacity)
	if d := b.reserve(b.capacity); d <= 0 {
		t.Fatalf("wait = %v, want a positive duration; a wrapped product reads as no wait at all", d)
	}
}

// The Rust core serializes this config; a rename on either side would silently
// disable shaping rather than fail, so the contract is pinned from both ends.
// The Rust half lives in net/gvproxy/config.rs
// (rate_limit_serializes_with_the_keys_the_bridge_reads) and asserts the same
// literal shape this test unmarshals.
func TestRateLimitConfigUnmarshalsTheJSONTheCoreEmits(t *testing.T) {
	// Byte-for-byte what GvproxyRateLimit produces for
	// NetworkRateLimit { tx_kbps: 10_000, rx_kbps: 20_000, tx_burst_bytes: 65_536, rx_burst_bytes: 131_072 }.
	const payload = `{"rate_limit":{"rx":{"size":250000,"refill_time_ms":100,"one_time_burst":131072},` +
		`"tx":{"size":125000,"refill_time_ms":100,"one_time_burst":65536}}}`

	var cfg GvproxyConfig
	if err := json.Unmarshal([]byte(payload), &cfg); err != nil {
		t.Fatalf("unmarshal: %v", err)
	}
	if cfg.RateLimit == nil {
		t.Fatal("rate_limit did not bind; the key the core emits is not the key this struct reads")
	}
	if err := cfg.RateLimit.Validate(); err != nil {
		t.Fatalf("the core's own output must validate: %v", err)
	}

	rx, tx := cfg.RateLimit.RX, cfg.RateLimit.TX
	if rx == nil || tx == nil {
		t.Fatalf("rx/tx did not bind: rx=%v tx=%v", rx, tx)
	}
	// Both directions must come back out at the rate the core meant: kbps*125
	// bytes/sec, i.e. size*1000/refill_time_ms.
	if got, want := rx.bytesPerSec(), int64(20_000*125); got != want {
		t.Errorf("rx rate = %d B/s, want %d", got, want)
	}
	if got, want := tx.bytesPerSec(), int64(10_000*125); got != want {
		t.Errorf("tx rate = %d B/s, want %d", got, want)
	}
	if rx.OneTimeBurst != 131_072 {
		t.Errorf("rx one_time_burst = %d, want 131072", rx.OneTimeBurst)
	}
	if tx.OneTimeBurst != 65_536 {
		t.Errorf("tx one_time_burst = %d, want 65536", tx.OneTimeBurst)
	}

	// And an omitted rate_limit must stay nil rather than bind an empty struct,
	// which is what makes wrapConn a no-op for an uncapped box.
	var bare GvproxyConfig
	if err := json.Unmarshal([]byte(`{"socket_path":"/tmp/x.sock"}`), &bare); err != nil {
		t.Fatalf("unmarshal bare: %v", err)
	}
	if !bare.RateLimit.unlimited() {
		t.Error("a config without rate_limit must read as unlimited")
	}
}

// Refilling must repay outstanding reservations before granting another burst.
func TestBucketRefillRepaysDebtBeforeFilling(t *testing.T) {
	for _, debt := range []int64{1500, maxFrameBytes / 2, maxFrameBytes, maxFrameBytes + 1500} {
		t.Run(fmt.Sprint(debt), func(t *testing.T) {
			clk := newFakeClock()
			b := newTokenBucket(bucketCfg(12500, 100), maxFrameBytes, clk.now)
			b.reserve(b.capacity)
			b.reserve(debt)
			clk.advance(time.Duration(b.capacity) * time.Second / 125000)
			b.waitNonNegative()
			if want := b.capacity - debt; b.tokens != want {
				t.Fatalf("tokens = %d, want %d after refilling one capacity with %d bytes of debt", b.tokens, want, debt)
			}
		})
	}
}

func TestRxMaximumFramesRespectSustainedRate(t *testing.T) {
	delivered := make(chan struct{}, 4)
	inner := newFakeConn(func(p []byte) (int, error) {
		delivered <- struct{}{}
		return len(p), nil
	})
	c := newShapedConn(inner, 4, &RateLimitConfig{RX: bucketCfg(12500, 100)}, nil)
	defer c.Close()
	frame := qemuFrame(bytes.Repeat([]byte{0x42}, maxFrameBytes))
	start := time.Now()
	for i := 0; i < 4; i++ {
		if _, err := c.Write(frame); err != nil {
			t.Fatal(err)
		}
		select {
		case <-delivered:
		case <-time.After(5 * time.Second):
			t.Fatal("frame was not delivered")
		}
	}
	// 4 frames minus the initial bucket: 196647 bytes / 125000 B/s = 1.573s.
	if elapsed := time.Since(start); elapsed < 1400*time.Millisecond {
		t.Fatalf("elapsed = %v, want at least 1.4s at 1000 kbps after the initial burst", elapsed)
	}
}

// ---------------------------------------------------------------------------
// tier 4: Phase 2 small-packet PPS dual-bucket shaping
// ---------------------------------------------------------------------------

// TestPpsDualBucketsDoNotThrottleLargeFramesAtDefaultRates verifies §7.1(a):
// 1,500B large-frame throughput at TX 100 Mbps + 15,000 PPS and RX 200 Mbps +
// 25,000 PPS is paced purely by the byte buckets, never by the PPS buckets.
func TestPpsDualBucketsDoNotThrottleLargeFramesAtDefaultRates(t *testing.T) {
	const frameSize = 1500
	cases := []struct {
		name     string
		kbps     int64
		pps      int64
		simSteps int // sustained frames after draining initial byte bucket
	}{
		{name: "TX_100Mbps_15kPPS", kbps: 100_000, pps: 15_000, simSteps: 10_000},
		{name: "RX_200Mbps_25kPPS", kbps: 200_000, pps: 25_000, simSteps: 20_000},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			clk := newFakeClock()
			byteBucket := newTokenBucket(bucketCfg(tc.kbps*125/10, 100), maxFrameBytes, clk.now)
			ppsBucket := newTokenBucket(bucketCfg(tc.pps, 1000), 1, clk.now)

			// Drain initial byte capacity using 1,500B frames.
			initialFrames := int(byteBucket.capacity/frameSize) + 1
			for i := 0; i < initialFrames; i++ {
				byteBucket.reserve(frameSize)
				if dPps := ppsBucket.reserve(1); dPps != 0 {
					t.Fatalf("initial burst frame %d unexpectedly throttled by PPS: %v", i, dPps)
				}
			}
			// Repay any initial overshoot on the byte axis.
			if d := byteBucket.waitNonNegative(); d > 0 {
				clk.advance(d)
			}

			var totalSim time.Duration
			var byteThrottles int
			for i := 0; i < tc.simSteps; i++ {
				dByte := byteBucket.reserve(frameSize)
				dPps := ppsBucket.reserve(1)
				if dPps != 0 {
					t.Fatalf("frame %d: 1,500B stream throttled by PPS (%v) when byteWait=%v", i, dPps, dByte)
				}
				if dByte > 0 {
					byteThrottles++
					clk.advance(dByte)
					totalSim += dByte
				}
			}
			if byteThrottles == 0 {
				t.Fatal("expected byte bucket to pace the 1,500B stream")
			}
			// Verify achieved byte rate matches configured kbps (within 1% rounding).
			bytesDelivered := float64(tc.simSteps * frameSize)
			wantBytesPerSec := float64(tc.kbps * 125)
			gotBytesPerSec := bytesDelivered / totalSim.Seconds()
			if gotBytesPerSec < wantBytesPerSec*0.99 || gotBytesPerSec > wantBytesPerSec*1.01 {
				t.Fatalf("large-frame throughput = %.0f B/s, want ~%.0f B/s", gotBytesPerSec, wantBytesPerSec)
			}
		})
	}
}

// TestPpsDualBucketsCapSmallPacketFloodBelowByteLimit verifies §7.1(b):
// 64B small-packet floods are strictly capped at configured TX/RX PPS
// (15,000 / 25,000 PPS) even though byte rate (7.68 / 12.8 Mbps) stays far
// below the 100 / 200 Mbps byte caps.
func TestPpsDualBucketsCapSmallPacketFloodBelowByteLimit(t *testing.T) {
	const frameSize = 64
	cases := []struct {
		name string
		kbps int64
		pps  int64
	}{
		{name: "TX_64B_flood_15kPPS", kbps: 100_000, pps: 15_000},
		{name: "RX_64B_flood_25kPPS", kbps: 200_000, pps: 25_000},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			clk := newFakeClock()
			byteBucket := newTokenBucket(bucketCfg(tc.kbps*125/10, 100), maxFrameBytes, clk.now)
			ppsBucket := newTokenBucket(bucketCfg(tc.pps, 1000), 1, clk.now)

			// Drain initial PPS capacity.
			for i := int64(0); i < tc.pps; i++ {
				if dByte := byteBucket.reserve(frameSize); dByte != 0 {
					t.Fatalf("initial burst frame %d unexpectedly hit byte cap: %v", i, dByte)
				}
				if dPps := ppsBucket.reserve(1); dPps != 0 {
					t.Fatalf("initial PPS capacity frame %d unexpectedly waited: %v", i, dPps)
				}
			}

			// Now flood 1 second worth of 64B packets; every packet must be paced by PPS, never bytes.
			var totalSim time.Duration
			for i := int64(0); i < tc.pps; i++ {
				dByte := byteBucket.reserve(frameSize)
				dPps := ppsBucket.reserve(1)
				if dByte != 0 {
					t.Fatalf("64B flood frame %d hit byte cap (%v) below %d kbps", i, dByte, tc.kbps)
				}
				if dPps <= 0 {
					t.Fatalf("64B flood frame %d was not throttled by PPS bucket", i)
				}
				clk.advance(dPps)
				totalSim += dPps
			}

			// Exact sustained packet rate: tc.pps packets in ~1.000s (within 1% sub-ns truncation).
			gotPps := float64(tc.pps) / totalSim.Seconds()
			if gotPps < float64(tc.pps)*0.99 || gotPps > float64(tc.pps)*1.01 {
				t.Fatalf("64B flood rate = %.1f PPS, want ~%d PPS (elapsed=%v)", gotPps, tc.pps, totalSim)
			}
		})
	}
}

// TestPpsOnlyConfigActivatesShapingAndDropsWhenFull verifies §7.1(c):
// setting ONLY tx_pps / rx_pps (with byte limits nil/0) activates shaping,
// sets Paced() correctly, and enforces RX queue drop bounds.
func TestPpsOnlyConfigActivatesShapingAndDropsWhenFull(t *testing.T) {
	t.Run("tx_pps only activates TX shaping without RX pacer", func(t *testing.T) {
		inner := newFakeConn(nil)
		cfg := &RateLimitConfig{TXPackets: bucketCfg(50, 1000)}
		if cfg.unlimited() {
			t.Fatal("TXPackets-only config must not report unlimited()")
		}
		wrapped := wrapConn(inner, 4, cfg)
		sc, ok := wrapped.(*shapedConn)
		if !ok {
			t.Fatal("wrapConn did not wrap TXPackets-only config")
		}
		defer sc.Close()
		if sc.Paced() {
			t.Fatal("TXPackets-only conn should not report Paced()")
		}
		if !sc.txShaped() || sc.rxShaped() {
			t.Fatalf("txShaped=%v rxShaped=%v, want true/false", sc.txShaped(), sc.rxShaped())
		}
		if sc.txTokenBucket != nil || sc.txPacketBucket == nil {
			t.Fatal("expected only txPacketBucket to be initialized")
		}
	})

	t.Run("rx_pps only activates RX pacer and drops when queue full", func(t *testing.T) {
		blocked := make(chan struct{})
		inner := newFakeConn(func(p []byte) (int, error) {
			<-blocked
			return len(p), nil
		})
		defer close(blocked)

		cfg := &RateLimitConfig{RXPackets: bucketCfg(20, 1000)}
		if cfg.unlimited() {
			t.Fatal("RXPackets-only config must not report unlimited()")
		}
		wrapped := wrapConn(inner, 4, cfg)
		sc, ok := wrapped.(*shapedConn)
		if !ok {
			t.Fatal("wrapConn did not wrap RXPackets-only config")
		}
		defer sc.Close()
		if !sc.Paced() {
			t.Fatal("RXPackets-only conn must report Paced() == true")
		}
		if sc.rxTokenBucket != nil || sc.rxPacketBucket == nil {
			t.Fatal("expected only rxPacketBucket to be initialized")
		}
		if sc.maxQueueBytes < 2*maxFrameBytes {
			t.Fatalf("maxQueueBytes = %d, want >= %d", sc.maxQueueBytes, 2*maxFrameBytes)
		}
		if cap(sc.queue) < 16 {
			t.Fatalf("queue cap = %d, want >= 16", cap(sc.queue))
		}

		frame := qemuFrame(bytes.Repeat([]byte{0x5A}, 64))
		for i := 0; i < 100; i++ {
			n, err := sc.Write(frame)
			if err != nil || n != len(frame) {
				t.Fatalf("Write %d = (%d, %v), want (%d, nil)", i, n, err, len(frame))
			}
		}
		snap := sc.stats.snapshot()
		if snap.RxDroppedFrames == 0 || snap.RxDroppedBytes == 0 {
			t.Fatalf("expected queue drops in RXPackets-only mode, got %+v", snap)
		}
	})
}

// TestRxDualQueuesShareSinglePacketBucket verifies §7.1(d):
// c.queue (standard path) and c.nativeQueue() (managed probe path) share ONE
// rxPacketBucket budget rather than granting independent budgets per queue.
func TestRxDualQueuesShareSinglePacketBucket(t *testing.T) {
	delivered := make(chan struct{}, 8)
	inner := newFakeConn(func(p []byte) (int, error) {
		delivered <- struct{}{}
		return len(p), nil
	})
	// 4 packets initial capacity, then 250ms per packet (4 PPS).
	cfg := &RateLimitConfig{RXPackets: bucketCfg(4, 1000)}
	sc := newShapedConn(inner, 4, cfg, nil)
	defer sc.Close()

	frame := qemuFrame(bytes.Repeat([]byte{0x33}, 64))
	start := time.Now()

	// Send 3 frames via c.queue and 3 frames via c.nativeQueue().
	// If each queue had its own 4-packet bucket, all 6 would pass with 0 wait.
	// With one shared 4-packet bucket, frames 5 and 6 must wait ~250ms each (~500ms total).
	for i := 0; i < 3; i++ {
		if _, err := sc.Write(frame); err != nil {
			t.Fatalf("Write %d: %v", i, err)
		}
		if _, err := sc.WriteChecked(frame, nil, func(_ context.Context) bool { return true }); err != nil {
			t.Fatalf("WriteChecked %d: %v", i, err)
		}
	}
	for i := 0; i < 6; i++ {
		select {
		case <-delivered:
		case <-time.After(3 * time.Second):
			t.Fatalf("only %d/6 frames delivered", i)
		}
	}
	elapsed := time.Since(start)
	if elapsed < 350*time.Millisecond {
		t.Fatalf("elapsed = %v, want >= 350ms; dual queues did not share rxPacketBucket", elapsed)
	}
	snap := sc.stats.snapshot()
	if snap.RxThrottledEvents < 2 || snap.RxThrottledNs < int64(400*time.Millisecond) {
		t.Fatalf("expected >=2 throttle events across shared bucket, got %+v", snap)
	}
}

// TestDualBucketCombinedWaitUsesMaxNotSum verifies §7.1(e):
// when both byte and PPS buckets are in deficit, TX and RX wait max(byteWait,
// ppsWait) — never the sum — and record a single throttle event with that wait.
func TestDualBucketCombinedWaitUsesMaxNotSum(t *testing.T) {
	t.Run("TX txWaitDuration returns max not sum", func(t *testing.T) {
		clk := newFakeClock()
		inner := newFakeConn(nil)
		cfg := &RateLimitConfig{
			TX:        bucketCfg(100_000, 1000), // 100 kB/s
			TXPackets: bucketCfg(10, 1000),      // 10 PPS
		}
		sc := newShapedConn(inner, 4, cfg, clk.now)
		defer sc.Close()

		// Case 1: byteWait = 200ms, ppsWait = 500ms -> max = 500ms (not 700ms).
		sc.txTokenBucket.reserve(sc.txTokenBucket.capacity + 20_000)
		sc.txPacketBucket.reserve(sc.txPacketBucket.capacity + 5)
		if got := sc.txWaitDuration(); got != 500*time.Millisecond {
			t.Fatalf("txWaitDuration = %v, want 500ms (max of 200ms and 500ms)", got)
		}

		// Advance 500ms: both buckets refilled concurrently, so both deficits are cleared.
		clk.advance(500 * time.Millisecond)
		if got := sc.txWaitDuration(); got != 0 {
			t.Fatalf("after 500ms txWaitDuration = %v, want 0", got)
		}

		// Refill both buckets back to capacity before Case 2.
		clk.advance(time.Second)

		// Case 2: byteWait = 600ms, ppsWait = 100ms -> max = 600ms (not 700ms).
		sc.txTokenBucket.reserve(sc.txTokenBucket.capacity + 60_000)
		sc.txPacketBucket.reserve(sc.txPacketBucket.capacity + 1)
		if got := sc.txWaitDuration(); got != 600*time.Millisecond {
			t.Fatalf("txWaitDuration = %v, want 600ms (max of 600ms and 100ms)", got)
		}
	})

	t.Run("RX pace records and sleeps max not sum", func(t *testing.T) {
		clk := newFakeClock()
		delivered := make(chan struct{}, 1)
		inner := newFakeConn(func(p []byte) (int, error) {
			delivered <- struct{}{}
			return len(p), nil
		})
		cfg := &RateLimitConfig{
			RX:        bucketCfg(100_000, 1000), // 100 kB/s -> 1500B deficit = 15ms
			RXPackets: bucketCfg(20, 1000),      // 20 PPS -> 1 frame deficit = 50ms
		}
		sc := newShapedConn(inner, 4, cfg, clk.now)
		defer sc.Close()

		// Drain both buckets to exactly 0 tokens.
		sc.rxTokenBucket.reserve(sc.rxTokenBucket.capacity)
		sc.rxPacketBucket.reserve(sc.rxPacketBucket.capacity)

		frame := qemuFrame(bytes.Repeat([]byte{0x77}, 1500))
		if _, err := sc.Write(frame); err != nil {
			t.Fatalf("Write: %v", err)
		}
		select {
		case <-delivered:
		case <-time.After(2 * time.Second):
			t.Fatal("frame was not delivered")
		}
		snap := sc.stats.snapshot()
		// byteWait = 15ms, ppsWait = 50ms -> single event with 50ms (NOT 65ms).
		if snap.RxThrottledEvents != 1 {
			t.Fatalf("RxThrottledEvents = %d, want 1", snap.RxThrottledEvents)
		}
		if got, want := time.Duration(snap.RxThrottledNs), 50*time.Millisecond; got != want {
			t.Fatalf("RxThrottledNs = %v, want %v (max of 15ms and 50ms)", got, want)
		}
	})
}

// TestTxPpsCountsSplitAndCoalescedFramesAccurately verifies that Read reuses
// framer.consume to charge split frames once upon completion and coalesced
// multi-frame reads by exact frame count (single-batch read boundary).
func TestTxPpsCountsSplitAndCoalescedFramesAccurately(t *testing.T) {
	clk := newFakeClock()
	chunks := make(chan []byte, 8)
	inner := &chunkConn{chunks: chunks}

	// 5 PPS: initial capacity = 5 tokens, each frame over capacity costs 200ms.
	cfg := &RateLimitConfig{TXPackets: bucketCfg(5, 1000)}
	sc := newShapedConn(inner, 4, cfg, clk.now)
	defer sc.Close()

	// 1. One 64B frame split across 3 reads: prefix(4) + body(30) + body(34).
	single := qemuFrame(bytes.Repeat([]byte{0xAB}, 64))
	chunks <- single[:4]
	chunks <- single[4:34]
	chunks <- single[34:]

	buf := make([]byte, 4096)
	for i := 0; i < 2; i++ {
		if _, err := sc.Read(buf); err != nil {
			t.Fatalf("split Read %d: %v", i, err)
		}
		if sc.txPacketBucket.tokens != 5 {
			t.Fatalf("after incomplete split Read %d: tokens = %d, want 5", i, sc.txPacketBucket.tokens)
		}
	}
	if _, err := sc.Read(buf); err != nil {
		t.Fatalf("final split Read: %v", err)
	}
	if sc.txPacketBucket.tokens != 4 {
		t.Fatalf("after completed split frame: tokens = %d, want 4", sc.txPacketBucket.tokens)
	}

	// 2. Five coalesced 64B frames delivered in a single Read call:
	// charges all 5 frames -> tokens drops from 4 to -1 (200ms debt for next Read).
	var batch []byte
	for i := 0; i < 5; i++ {
		batch = append(batch, qemuFrame(bytes.Repeat([]byte{byte(i)}, 64))...)
	}
	chunks <- batch
	if _, err := sc.Read(buf); err != nil {
		t.Fatalf("coalesced Read: %v", err)
	}
	if sc.txPacketBucket.tokens != -1 {
		t.Fatalf("after 5 coalesced frames: tokens = %d, want -1", sc.txPacketBucket.tokens)
	}
	if got, want := sc.txWaitDuration(), 200*time.Millisecond; got != want {
		t.Fatalf("debt wait after coalesced batch = %v, want %v", got, want)
	}
}

type chunkConn struct {
	net.Conn
	chunks chan []byte
}

func (c *chunkConn) Read(p []byte) (int, error) {
	b, ok := <-c.chunks
	if !ok {
		return 0, io.EOF
	}
	return copy(p, b), nil
}

func (c *chunkConn) Close() error { return nil }

// TestTxPpsOnlyReadDeadlineAndCloseInterruptThrottle verifies that read
// deadlines and Close interrupt PPS-only TX sleeps cleanly without mutating
// the packet bucket deficit.
func TestTxPpsOnlyReadDeadlineAndCloseInterruptThrottle(t *testing.T) {
	t.Run("SetReadDeadline interrupts PPS-only TX throttle", func(t *testing.T) {
		inner, peer := net.Pipe()
		clk := newFakeClock()
		cfg := &RateLimitConfig{TXPackets: bucketCfg(1, 1000)}
		sc := newShapedConn(inner, 4, cfg, clk.now)
		defer func() { _ = sc.Close(); _ = peer.Close() }()

		// Put TX packet bucket 30 seconds in debt.
		sc.txPacketBucket.reserve(sc.txPacketBucket.capacity + 30)
		if err := sc.SetReadDeadline(time.Now().Add(50 * time.Millisecond)); err != nil {
			t.Fatal(err)
		}
		var buf [1]byte
		_, err := sc.Read(buf[:])
		var netErr net.Error
		if !errors.Is(err, os.ErrDeadlineExceeded) || !errors.As(err, &netErr) || !netErr.Timeout() {
			t.Fatalf("Read error = %v, want deadline timeout", err)
		}
		if sc.txPacketBucket.tokens != -30 {
			t.Fatalf("deadline mutated txPacketBucket tokens = %d, want -30", sc.txPacketBucket.tokens)
		}
		snap := sc.stats.snapshot()
		if snap.TxThrottledEvents != 1 || snap.TxThrottledNs != int64(30*time.Second) {
			t.Fatalf("unexpected TX throttle stats: %+v", snap)
		}
	})

	t.Run("Close interrupts PPS-only TX throttle", func(t *testing.T) {
		inner, peer := net.Pipe()
		clk := newFakeClock()
		cfg := &RateLimitConfig{TXPackets: bucketCfg(1, 1000)}
		sc := newShapedConn(inner, 4, cfg, clk.now)
		defer peer.Close()

		sc.txPacketBucket.reserve(sc.txPacketBucket.capacity + 30)
		errCh := make(chan error, 1)
		go func() {
			var buf [1]byte
			_, err := sc.Read(buf[:])
			errCh <- err
		}()
		time.Sleep(30 * time.Millisecond)
		_ = sc.Close()
		select {
		case err := <-errCh:
			if !errors.Is(err, net.ErrClosed) {
				t.Fatalf("Read error = %v, want net.ErrClosed", err)
			}
		case <-time.After(2 * time.Second):
			t.Fatal("Close did not interrupt PPS-only TX throttle")
		}
	})
}

func TestRateLimitConfigUnmarshalsPpsFieldsFromCoreJSON(t *testing.T) {
	const payload = `{"rate_limit":{"rx":{"size":250000,"refill_time_ms":100},` +
		`"tx":{"size":125000,"refill_time_ms":100},` +
		`"rx_packets":{"size":25000,"refill_time_ms":1000},` +
		`"tx_packets":{"size":15000,"refill_time_ms":1000}}}`

	var cfg GvproxyConfig
	if err := json.Unmarshal([]byte(payload), &cfg); err != nil {
		t.Fatalf("unmarshal: %v", err)
	}
	if cfg.RateLimit == nil {
		t.Fatal("rate_limit did not bind")
	}
	if err := cfg.RateLimit.Validate(); err != nil {
		t.Fatalf("Validate(): %v", err)
	}
	if cfg.RateLimit.RXPackets == nil || cfg.RateLimit.RXPackets.unitsPerSec() != 25_000 {
		t.Fatalf("rx_packets = %+v, want 25000 PPS", cfg.RateLimit.RXPackets)
	}
	if cfg.RateLimit.TXPackets == nil || cfg.RateLimit.TXPackets.unitsPerSec() != 15_000 {
		t.Fatalf("tx_packets = %+v, want 15000 PPS", cfg.RateLimit.TXPackets)
	}
}
