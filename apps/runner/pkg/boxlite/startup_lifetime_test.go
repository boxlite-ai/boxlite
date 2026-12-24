// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"context"
	"io"
	"net/http"
	"net/http/httptest"
	"sync"
	"sync/atomic"
	"testing"
	"testing/synctest"
	"time"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
)

type leaseWaitContext struct {
	context.Context
	waiting chan struct{}
	once    sync.Once
}

type observedRead func(context.Context) (*sdk.BoxInfo, error)

func (r observedRead) Info(ctx context.Context) (*sdk.BoxInfo, error) { return r(ctx) }

func TestStartupReadCancellation(t *testing.T) {
	for _, step := range []string{"before", "after"} {
		t.Run(step, func(t *testing.T) {
			base, cancel := context.WithCancel(t.Context())
			defer cancel()
			policy := &dto.OutboundNetworkPolicy{Mode: sdk.NetworkModeEnabled}
			ctx, obs := dto.ObserveStartup(base, policy)
			ctx = context.WithoutCancel(ctx)
			reads := 0
			info := &sdk.BoxInfo{ID: "native", State: sdk.StateStopped, Network: &sdk.NetworkInfo{Outbound: sdk.OutboundNetworkInfo{Mode: sdk.NetworkModeEnabled}}}
			read := observedRead(func(ctx context.Context) (*sdk.BoxInfo, error) {
				reads++
				if step == "before" || reads == 2 {
					cancel()
				}
				return info, nil
			})
			err := obs.Before(ctx, read)
			if step == "before" {
				if err == nil || reads != 1 {
					t.Fatalf("accepted cancelled preflight, reads=%d", reads)
				}
				return
			}
			if err != nil {
				t.Fatal(err)
			}
			info.StartedAt = time.Now()
			obs.After(ctx, read)
			if obs.Confirms(info) || reads != 2 {
				t.Fatalf("accepted cancelled observation, reads=%d", reads)
			}
		})
	}
}

func (c *leaseWaitContext) Done() <-chan struct{} {
	c.once.Do(func() { close(c.waiting) })
	return c.Context.Done()
}

func TestSealedTargetWaiters(t *testing.T) {
	useVolumeMountBasePath(t, t.TempDir())
	for _, op := range []string{"create", "start", "stop", "destroy", "recover", "export", "import"} {
		t.Run(op, func(t *testing.T) {
			var calls atomic.Int32
			c := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
				calls.Add(1)
				w.WriteHeader(http.StatusNotFound)
			})
			lease, err := c.checkpointOperations().Lock(t.Context(), "target")
			if err != nil {
				t.Fatal(err)
			}
			defer lease.Close()
			ctx := &leaseWaitContext{Context: t.Context(), waiting: make(chan struct{})}
			done := make(chan error, 1)
			go func() {
				var err error
				switch op {
				case "create":
					_, _, err = c.Create(ctx, dto.CreateBoxDTO{Id: "target", Image: "alpine", OutboundEnabled: new(bool)})
				case "start":
					_, err = c.Start(ctx, "target", nil, nil)
				case "stop":
					err = c.Stop(ctx, "target", false)
				case "destroy":
					err = c.Destroy(ctx, "target")
				case "recover":
					err = c.RecoverBox(ctx, "target", dto.RecoverBoxDTO{OutboundEnabled: new(bool)})
				case "export":
					_, err = c.ExportBox(ctx, "target", c.homeDir)
				case "import":
					err = c.ImportBox(ctx, "target", "missing")
				}
				done <- err
			}()
			select {
			case <-ctx.waiting:
			case err := <-done:
				t.Fatalf("operation exited before target wait: %v", err)
			case <-time.After(5 * time.Second):
				t.Fatal("did not reach lease wait")
			}
			c.mu.Lock()
			c.sealAdmissionsLocked()
			c.mu.Unlock()
			if err := lease.Close(); err != nil {
				t.Fatal(err)
			}
			if err := <-done; !sdk.IsStopped(err) || calls.Load() != 0 {
				t.Fatalf("sealed target: %v, %d native requests", err, calls.Load())
			}
		})
	}
}

func TestShutdownBeforeNativeAccess(t *testing.T) {
	c := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
		t.Errorf("access after seal: %s", r.URL)
		http.NotFound(w, r)
	})
	n := nativeCheckpointRecovery{client: c, target: "target"}
	if err := c.Shutdown(t.Context(), time.Second); err != nil {
		t.Fatal(err)
	}
	ctx := t.Context()
	for name, call := range map[string]func() error{
		"restore lookup":   func() error { _, err := n.Lookup(ctx, "target", ""); return err },
		"candidate lookup": func() error { _, err := n.Lookup(ctx, "candidate", "restore-key"); return err },
		"restore remove":   func() error { return n.Remove(ctx, "native") },
		"image list":       func() error { _, err := c.ListImages(ctx); return err },
		"fetch":            func() error { _, err := c.getOrFetchBox(ctx, "target"); return err },
		"ssh":              func() error { return c.WatchSSHUsage(ctx, "native", func(*sdk.SSHUsageBatch) {}) },
	} {
		if err := call(); !sdk.IsStopped(err) {
			t.Errorf("%s: %v", name, err)
		}
	}
}

func checkShutdownDuringRead(t *testing.T, c *Client, release chan struct{}) {
	t.Helper()
	done := make(chan error, 1)
	go func() { done <- c.Shutdown(t.Context(), 25*time.Second) }()
	select {
	case err := <-done:
		if err != nil {
			t.Errorf("shutdown: %v", err)
		}
	case <-time.After(2 * time.Second):
		t.Error("shutdown blocked behind read")
		close(release)
		<-done
		return
	}
	closed := make(chan error, 1)
	go func() { closed <- c.Close() }()
	select {
	case err := <-closed:
		close(release)
		t.Errorf("Close returned before native read: %v", err)
		return
	case <-time.After(30 * time.Millisecond):
	}
	close(release)
	if err := <-closed; err != nil {
		t.Error(err)
	}
}

func TestDrainNativeSealsBeforeWaiting(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		c := new(Client)
		if err := c.admitNative(); err != nil {
			t.Fatal(err)
		}
		done := make(chan struct{})
		go func() { c.drainNative(); close(done) }()
		synctest.Wait()
		select {
		case <-done:
			t.Error("drained while a startup was still admitted")
		default:
		}
		if err := c.admitNative(); !sdk.IsStopped(err) {
			t.Errorf("late startup returned %v", err)
		}
		c.nativeCalls.Done()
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
			checkShutdownDuringRead(t, c, release)
			<-done
			before := requests.Load()
			c.mu.Lock()
			c.sealAdmissionsLocked()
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
			checkShutdownDuringRead(t, c, release)
			if err := <-done; err != nil {
				t.Fatal(err)
			}
			c.mu.Lock()
			c.sealAdmissionsLocked()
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

func TestShutdownDuringNativeLookup(t *testing.T) {
	for _, operation := range []string{"ssh", "import"} {
		t.Run(operation, func(t *testing.T) {
			entered, release := make(chan struct{}), make(chan struct{})
			var calls atomic.Int32
			client := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
				if calls.Add(1) == 1 {
					close(entered)
					<-release
				}
				w.Header().Set("Content-Type", "application/json")
				w.WriteHeader(http.StatusNotFound)
				_, _ = io.WriteString(w, `{"error":{"code":"not_found","message":"missing"}}`)
			})
			resume := sync.OnceFunc(func() { close(release) })
			defer resume()
			done := make(chan error, 1)
			go func() {
				if operation == "ssh" {
					done <- client.WatchSSHUsage(t.Context(), "target", func(*sdk.SSHUsageBatch) {})
					return
				}
				done <- client.ImportBox(t.Context(), "target", "missing")
			}()
			select {
			case <-entered:
			case err := <-done:
				t.Fatalf("lookup exited early: %v", err)
			case <-time.After(5 * time.Second):
				t.Fatal("lookup never started")
			}
			if err := client.Shutdown(t.Context(), time.Second); err != nil {
				t.Fatal(err)
			}
			if operation == "import" {
				resume()
			}
			select {
			case err := <-done:
				if operation == "import" && !sdk.IsStopped(err) {
					t.Errorf("expected shutdown to stop import after lookup, got %v", err)
				}
				if calls.Load() != 1 {
					t.Errorf("unexpected request after shutdown, calls=%d", calls.Load())
				}
			case <-time.After(2 * time.Second):
				t.Fatal("shutdown did not interrupt the pending subscription")
			}
		})
	}
}

func TestCloseWaitsForTimedOutRecovery(t *testing.T) {
	useVolumeMountBasePath(t, t.TempDir())
	deleting, release := make(chan struct{}), make(chan struct{})
	resume := sync.OnceFunc(func() { close(release) })
	defer resume()
	var creates atomic.Int32
	c := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
		switch r.Method {
		case http.MethodDelete:
			close(deleting)
			<-release
			w.WriteHeader(http.StatusNoContent)
		case http.MethodPost:
			creates.Add(1)
			http.NotFound(w, r)
		default:
			http.NotFound(w, r)
		}
	})
	result := make(chan error, 1)
	handler := http.TimeoutHandler(http.HandlerFunc(func(_ http.ResponseWriter, r *http.Request) {
		result <- c.RecoverBox(r.Context(), "target", dto.RecoverBoxDTO{OutboundEnabled: new(bool)})
	}), time.Second, "timeout")
	response := httptest.NewRecorder()
	handler.ServeHTTP(response, httptest.NewRequest(http.MethodPost, "/recover", nil))
	if response.Code != http.StatusServiceUnavailable {
		t.Fatalf("recovery returned before timeout: %d", response.Code)
	}
	select {
	case <-deleting:
	default:
		t.Fatal("delete did not start before HTTP timeout")
	}
	if err := c.Shutdown(t.Context(), time.Second); err != nil {
		t.Fatal(err)
	}
	drained := make(chan struct{})
	go func() { c.nativeCalls.Wait(); close(drained) }()
	closed := make(chan error, 1)
	go func() { closed <- c.Close() }()
	select {
	case <-drained:
		t.Error("native lifetime ended while deletion was still in progress")
	case err := <-closed:
		t.Errorf("Close returned before recovery finished: %v", err)
		resume()
		<-result
		return
	case <-time.After(50 * time.Millisecond):
	}
	resume()
	if err := <-result; err == nil || creates.Load() != 0 {
		t.Errorf("unexpected recreation after shutdown: %v, creates=%d", err, creates.Load())
	}
	if err := <-closed; err != nil {
		t.Fatal(err)
	}
}
