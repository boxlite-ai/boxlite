// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0
package sshusage

import (
	"context"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"math"
	"sync"
	"sync/atomic"
	"testing"
	"testing/synctest"
	"time"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/common-go/pkg/featureusage"
)

func logger() *slog.Logger { return slog.New(slog.NewTextHandler(io.Discard, nil)) }

type watchFunc func(context.Context, string, func(*boxlite.SSHUsageBatch)) error

func (f watchFunc) WatchSSHUsage(ctx context.Context, id string, receive func(*boxlite.SSHUsageBatch)) error {
	return f(ctx, id, receive)
}

func await[T any](t *testing.T, ch <-chan T) T {
	t.Helper()
	select {
	case value := <-ch:
		return value
	case <-time.After(4 * time.Second):
		t.Fatal("timed out waiting for subscription")
	}
	panic("unreachable")
}

func TestSSHUsageInventoryKeepsOneWatchPerRunningCloudBox(t *testing.T) {
	calls := make(chan string, 150)
	exits := make(chan string, 150)
	src := watchFunc(func(ctx context.Context, id string, _ func(*boxlite.SSHUsageBatch)) error {
		calls <- id
		<-ctx.Done()
		exits <- id
		return ctx.Err()
	})
	c := New(t.Context(), src, nil, logger())
	defer c.Close()
	var boxes []boxlite.BoxInfo
	for i := 0; i < 70; i++ {
		boxes = append(boxes, boxlite.BoxInfo{ID: fmt.Sprint(i), Name: fmt.Sprintf("Box%09d", i), Running: true})
	}
	boxes = append(boxes, boxlite.BoxInfo{ID: "local", Name: "local-box", Running: true}, boxlite.BoxInfo{ID: "stopped", Name: "CloudBox1234"})
	c.Reconcile(boxes)
	c.Reconcile(boxes)
	seen := map[string]bool{}
	for range 70 {
		seen[await(t, calls)] = true
	}
	for i := range 70 {
		if !seen[fmt.Sprint(i)] {
			t.Fatalf("missing subscription %d", i)
		}
	}
	boxes[0].PID++
	c.Reconcile(boxes)
	if got := await(t, exits); got != "0" {
		t.Fatalf("closed %s", got)
	}
	if got := await(t, calls); got != "0" {
		t.Fatalf("restarted %s", got)
	}
	c.Reconcile(nil)
	c.Close()
	if len(exits) != 70 || len(calls) != 0 {
		t.Fatalf("remaining exits=%d extra subscriptions=%d", len(exits), len(calls))
	}
}

func TestSSHUsageReconnectsAndPreservesPublicIdentity(t *testing.T) {
	attempts := make(chan string, 4)
	events := make(chan featureusage.Event, 4)
	count := 0
	src := watchFunc(func(ctx context.Context, id string, receive func(*boxlite.SSHUsageBatch)) error {
		attempts <- id
		count++
		if count == 1 {
			return errors.New("guest disconnected")
		}
		receive(&boxlite.SSHUsageBatch{Events: []boxlite.SSHUsageEvent{{ID: "bad", OccurredAtMS: math.MaxUint64}, {ID: "accepted", OccurredAtMS: 1234}}, DroppedTotal: 2})
		<-ctx.Done()
		return ctx.Err()
	})
	c := New(t.Context(), src, func(e featureusage.Event) bool { events <- e; return true }, logger())
	defer c.Close()
	c.Reconcile([]boxlite.BoxInfo{{ID: "native", Name: "CloudBox1234", Running: true}})
	if got := await(t, events); got.BoxID != "CloudBox1234" || got.Kind != featureusage.SSH || got.ID != "accepted" || got.OccurredAt.UnixMilli() != 1234 {
		t.Fatal(got)
	}
	if len(attempts) != 2 || len(events) != 0 {
		t.Fatalf("attempts=%d extra events=%d", len(attempts), len(events))
	}
}

func TestSSHUsageUnsupportedGuestStaysSkippedUntilNewRun(t *testing.T) {
	attempts := make(chan string, 4)
	src := watchFunc(func(_ context.Context, id string, _ func(*boxlite.SSHUsageBatch)) error {
		attempts <- id
		return &boxlite.Error{Code: boxlite.ErrUnsupported}
	})
	c := New(t.Context(), src, nil, logger())
	defer c.Close()
	boxes := []boxlite.BoxInfo{{ID: "native", Name: "CloudBox1234", Running: true}}
	c.Reconcile(boxes)
	<-c.active["native"].done
	c.Reconcile(boxes)
	if len(attempts) != 1 {
		t.Fatal("retried unsupported guest")
	}
	boxes[0].StartedAt = time.Now()
	c.Reconcile(boxes)
	<-c.active["native"].done
	if len(attempts) != 2 {
		t.Fatal("new run was skipped")
	}
}

func TestSSHUsageRejectsLateBatchFromReplacedRun(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		var events []featureusage.Event
		watches := 0
		src := watchFunc(func(ctx context.Context, _ string, receive func(*boxlite.SSHUsageBatch)) error {
			watches++
			if watches == 1 {
				<-ctx.Done()
				receive(&boxlite.SSHUsageBatch{Events: []boxlite.SSHUsageEvent{{ID: "stale"}}})
				return ctx.Err()
			}
			receive(&boxlite.SSHUsageBatch{Events: []boxlite.SSHUsageEvent{{ID: "current"}}})
			<-ctx.Done()
			return ctx.Err()
		})
		c := New(t.Context(), src, func(e featureusage.Event) bool { events = append(events, e); return true }, logger())
		defer c.Close()
		box := boxlite.BoxInfo{ID: "native", Name: "CloudBox1234", Running: true, PID: 77}
		c.Reconcile([]boxlite.BoxInfo{box})
		synctest.Wait()
		box.PID++
		c.Reconcile([]boxlite.BoxInfo{box})
		synctest.Wait()
		if watches != 2 || len(events) != 1 || events[0].ID != "current" {
			t.Fatalf("watches=%d events=%+v", watches, events)
		}
	})
}

func TestSSHUsageCloseInterruptsBackoffAndPreventsRestart(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		attempts := 0
		src := watchFunc(func(context.Context, string, func(*boxlite.SSHUsageBatch)) error {
			attempts++
			return errors.New("disconnected")
		})
		c := New(t.Context(), src, nil, logger())
		boxes := []boxlite.BoxInfo{
			{ID: "invalid", Name: "CloudBox-234", Running: true},
			{ID: "native", Name: "CloudBox1234", Running: true},
		}
		c.Reconcile(boxes)
		synctest.Wait()
		start := time.Now()
		c.Close()
		if time.Since(start) != 0 || attempts != 1 {
			t.Fatalf("close took %v after %d attempts", time.Since(start), attempts)
		}
		c.Reconcile(boxes)
		synctest.Wait()
		if attempts != 1 || c.wanted != nil {
			t.Fatal("reconciled inventory after close")
		}
	})
}

func TestSSHUsageWaitsForReaderAfterInventoryOmission(t *testing.T) {
	started := make(chan struct{})
	stopping := make(chan struct{})
	release := make(chan struct{})
	finished := make(chan struct{})
	replacement := make(chan bool, 1)
	events := make(chan featureusage.Event, 1)
	var calls atomic.Int32
	src := watchFunc(func(ctx context.Context, _ string, receive func(*boxlite.SSHUsageBatch)) error {
		if calls.Add(1) == 1 {
			close(started)
			<-ctx.Done()
			close(stopping)
			<-release
			receive(&boxlite.SSHUsageBatch{Events: []boxlite.SSHUsageEvent{{ID: "last-login", OccurredAtMS: 1234}}})
			close(finished)
			return ctx.Err()
		}
		select {
		case <-finished:
			replacement <- true
		default:
			replacement <- false
		}
		<-ctx.Done()
		return ctx.Err()
	})
	c := New(t.Context(), src, func(e featureusage.Event) bool { events <- e; return true }, logger())
	defer c.Close()
	releaseReader := sync.OnceFunc(func() { close(release) })
	defer releaseReader()
	boxes := []boxlite.BoxInfo{{ID: "native", Name: "CloudBox1234", Running: true, PID: 77}}
	c.Reconcile(boxes)
	await(t, started)
	c.Reconcile(nil)
	await(t, stopping)
	c.Reconcile(boxes)
	select {
	case <-replacement:
		t.Fatal("replacement opened before the canceled reader returned")
	case <-time.After(250 * time.Millisecond):
	}
	releaseReader()
	if !await(t, replacement) {
		t.Fatal("replacement overlapped the reader")
	}
	if got := await(t, events); got.ID != "last-login" || got.BoxID != boxes[0].Name {
		t.Fatalf("last batch reported with wrong identity: %+v", got)
	}
}
