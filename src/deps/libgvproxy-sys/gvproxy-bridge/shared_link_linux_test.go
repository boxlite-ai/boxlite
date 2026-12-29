package main

import (
	"context"
	"errors"
	"io"
	"net"
	"testing"
	"time"
)

func TestSharedHangupWhileThrottled(t *testing.T) {
	for _, closeFirst := range []bool{true, false} {
		t.Run(map[bool]string{true: "before", false: "during"}[closeFirst], func(t *testing.T) {
			listener, err := net.ListenUnix("unix", &net.UnixAddr{Name: managedSocketConfig(t).SocketPath, Net: "unix"})
			if err != nil {
				t.Fatal(err)
			}
			defer listener.Close()
			peer, err := net.DialUnix("unix", nil, listener.Addr().(*net.UnixAddr))
			if err != nil {
				t.Fatal(err)
			}
			defer peer.Close()
			stream, err := listener.AcceptUnix()
			if err != nil {
				t.Fatal(err)
			}
			limits := &RateLimitConfig{TX: bucketCfg(1, 3600000)}
			link := wrapSharedConn(stream, 4, limits, func() {}).(*shapedConn)
			defer link.waitWriters()
			defer link.Close()
			link.txTokenBucket.reserve(maxFrameBytes + 1)
			if _, err := peer.Write([]byte("unread")); err != nil {
				t.Fatal(err)
			}
			if closeFirst {
				if err := peer.CloseWrite(); err != nil {
					t.Fatal(err)
				}
			}
			done := make(chan error, 1)
			go func() {
				_, err := link.Read(make([]byte, 8))
				done <- err
			}()
			if !closeFirst {
				waitDelivery(t, func() bool { return link.stats.txThrottledEvents.Load() != 0 })
				select {
				case err := <-done:
					t.Fatalf("unread data ended a live throttle: %v", err)
				default:
				}
				if err := peer.CloseWrite(); err != nil {
					t.Fatal(err)
				}
			}
			select {
			case err := <-done:
				if !errors.Is(err, io.EOF) {
					t.Fatalf("half-close with buffered data: %v", err)
				}
			case <-time.After(time.Second):
				t.Fatal("throttled read failed to notice half-close")
			}
		})
	}
}

func TestSharedUnpacedQueueBounds(t *testing.T) {
	for _, size := range []int{64, maxFrameBytes} {
		inner, peer := net.Pipe()
		entered := make(chan struct{})
		out := &firstFragmentWrite{Conn: inner, entered: entered}
		link := wrapSharedConn(out, 4, nil, func() {}).(*shapedConn)
		defer peer.Close()
		defer link.Close()
		if !link.Paced() || link.rxTokenBucket != nil {
			t.Fatal("shared unlimited link must delegate admission to an unpaced queue")
		}
		frame := make([]byte, size)
		link.Write(frame)
		select {
		case <-entered:
		case <-time.After(time.Second):
			t.Fatal("guest write never started")
		}
		limit := min(cap(link.queue), int(link.maxQueueBytes)/size)
		for range limit + 1 {
			if n, err := link.Write(frame); n != size || err != nil {
				t.Fatalf("queue applied backpressure: n=%d err=%v", n, err)
			}
		}
		stats := link.stats.snapshot()
		if stats.RxDroppedFrames != 1 || stats.RxDroppedBytes != int64(size) || len(link.queue) != limit {
			t.Fatalf("overflow with frame size %d: stats %+v len %d", size, stats, len(link.queue))
		}
		link.Close()
		link.waitWriters()
		if link.queueBytes.Load() != 0 || link.queueFrames.Load() != 0 {
			t.Fatal("shutdown retained queued frames")
		}
	}
}

func TestSharedUnpacedDeliveryChecks(t *testing.T) {
	inner, peer := net.Pipe()
	defer peer.Close()
	released := make(chan struct{}, 1)
	link := wrapSharedConn(inner, 0, nil, func() { released <- struct{}{} }).(*shapedConn)
	defer link.waitWriters()
	defer link.Close()

	link.Write([]byte("a"))
	stale := newUDPLinkGeneration()
	link.WriteGuestFrame([]byte("b"), stale)
	stale.seal()
	link.WriteChecked([]byte("c"), nil, func(context.Context) bool { return false })
	link.WriteChecked([]byte("d"), func() bool { return false }, nil)
	link.Write([]byte("e"))
	peer.SetReadDeadline(time.Now().Add(time.Second))
	var data [2]byte
	if _, err := io.ReadFull(peer, data[:]); err != nil || string(data[:]) != "ae" {
		t.Fatalf("expected admitted frames only, got %q: %v", data, err)
	}
	waitDelivery(t, func() bool { return link.stats.rxDroppedFrames.Load() == 3 })

	peer.Close()
	link.Write([]byte("f"))
	select {
	case <-released:
	case <-time.After(time.Second):
		t.Fatal("fatal write did not trigger release")
	}
}
