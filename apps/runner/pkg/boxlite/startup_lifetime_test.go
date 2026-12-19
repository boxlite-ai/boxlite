// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"io"
	"net/http"
	"net/http/httptest"
	"sync/atomic"
	"testing"
	"testing/synctest"
	"time"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
)

func TestDrainStartupsSealsBeforeWaiting(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		c := new(Client)
		if err := c.admitStartup(); err != nil {
			t.Fatal(err)
		}
		done := make(chan struct{})
		go func() { c.DrainStartups(); close(done) }()
		synctest.Wait()
		select {
		case <-done:
			t.Error("drained while a startup was still admitted")
		default:
		}
		if err := c.admitStartup(); !sdk.IsStopped(err) {
			t.Errorf("late startup returned %v", err)
		}
		c.startups.Done()
		<-done
	})
}

func TestInventoryAndHealthReadLifetime(t *testing.T) {
	for _, op := range []string{"inventory", "metrics", "ping"} {
		t.Run(op, func(t *testing.T) {
			entered, release := make(chan struct{}), make(chan struct{})
			var requests atomic.Int32
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				if requests.Add(1) == 1 {
					close(entered)
					<-release
				}
				w.WriteHeader(http.StatusServiceUnavailable)
			}))
			defer server.Close()
			rt, err := sdk.NewRest(sdk.BoxliteRestOptions{URL: server.URL})
			if err != nil {
				t.Fatal(err)
			}
			c := &Client{runtime: rt}
			defer c.Close()
			read := func() error {
				switch op {
				case "inventory":
					_, err := c.ListInfo(t.Context())
					return err
				case "metrics":
					_, err := c.Metrics(t.Context())
					return err
				default:
					return c.Ping(t.Context())
				}
			}
			done := make(chan error, 1)
			go func() { done <- read() }()
			select {
			case <-entered:
			case err := <-done:
				close(release)
				t.Fatalf("SDK read returned early: %v", err)
			case <-time.After(5 * time.Second):
				close(release)
				t.Fatal("SDK read did not start")
			}
			if c.mu.TryLock() {
				c.mu.Unlock()
				t.Error("reader did not hold off client teardown")
			}
			close(release)
			<-done
			before := requests.Load()
			c.mu.Lock()
			c.closeUploadAdmissionsLocked()
			c.mu.Unlock()
			if err := read(); !sdk.IsStopped(err) || requests.Load() != before {
				t.Errorf("late %s read reached SDK: %v", op, err)
			}
		})
	}
}

func TestStartupLookupLifetime(t *testing.T) {
	for _, preflight := range []bool{true, false} {
		t.Run(map[bool]string{true: "credential", false: "saved"}[preflight], func(t *testing.T) {
			entered, release := make(chan struct{}), make(chan struct{})
			var reads atomic.Int32
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				if reads.Add(1) == 1 {
					close(entered)
					<-release
				}
				w.Header().Set("Content-Type", "application/json")
				_, _ = io.WriteString(w, checkpointWireBox("native-1", "box-1", "stopped", "alpine:latest"))
			}))
			defer server.Close()
			rt, err := sdk.NewRest(sdk.BoxliteRestOptions{URL: server.URL})
			if err != nil {
				t.Fatal(err)
			}
			c := &Client{runtime: rt}
			defer c.Close()
			lookup := func() error {
				if preflight {
					_, err := c.BoxExists(t.Context(), "box-1")
					return err
				}
				_, err := c.SavedBoxInfo(t.Context(), "box-1")
				return err
			}
			done := make(chan error, 1)
			go func() { done <- lookup() }()
			select {
			case <-entered:
			case <-time.After(5 * time.Second):
				close(release)
				t.Fatal("lookup did not reach the SDK")
			}
			if c.mu.TryLock() {
				c.mu.Unlock()
				t.Error("shutdown acquired the client lock during an active lookup")
			}
			close(release)
			if err := <-done; err != nil {
				t.Fatal(err)
			}
			c.mu.Lock()
			c.closeUploadAdmissionsLocked()
			c.mu.Unlock()
			if err := lookup(); !sdk.IsStopped(err) || reads.Load() != 1 {
				t.Errorf("late lookup entered runtime: %d reads, error %v", reads.Load(), err)
			}
			if _, err := c.Start(t.Context(), "../late", nil, nil); !sdk.IsStopped(err) {
				t.Errorf("late Start entered preparation: %v", err)
			}
			if _, _, err := c.Create(t.Context(), dto.CreateBoxDTO{Id: "../late"}); !sdk.IsStopped(err) {
				t.Errorf("late Create entered preparation: %v", err)
			}
		})
	}
}
