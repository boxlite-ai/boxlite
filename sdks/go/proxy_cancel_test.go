//go:build boxlite_dev && unix

package boxlite

import (
	"context"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"sync"
	"sync/atomic"
	"testing"
)

// Pause after Create selects cancellation but before it checks the result queue.
type cancellationBarrier struct {
	context.Context
	once     sync.Once
	onCancel func()
}

func (c *cancellationBarrier) Err() error {
	err := c.Context.Err()
	if err != nil {
		c.once.Do(c.onCancel)
	}
	return err
}

func TestProxyCreateCancellationHandoff(t *testing.T) {
	for _, buffered := range []bool{true, false} {
		ctx, cancel := context.WithCancel(context.Background())
		release := make(chan struct{})
		var posts atomic.Int32
		peer := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, req *http.Request) {
			if req.URL.Path == "/v1/config" {
				_, _ = io.WriteString(w, managedCapability)
				return
			}
			posts.Add(1)
			cancel()
			<-release
			w.WriteHeader(http.StatusRequestTimeout)
			_, _ = io.WriteString(w, `{"boxId":"admitted-box"}`)
		}))
		defer peer.Close()
		resume := sync.OnceFunc(func() { close(release) })
		defer resume()
		defer cancel()
		r, err := NewRest(BoxliteRestOptions{URL: peer.URL})
		if err != nil {
			t.Fatal(err)
		}
		defer r.Close()
		barrier := &cancellationBarrier{Context: ctx, onCancel: func() {
			if buffered {
				resume()
				waitForEmptyActiveHandles(t, "408 claimed")
				// Close joins the drain loop, so the claimed callback has sent.
				_ = r.Close()
			}
		}}
		_, err = r.Create(barrier, "alpine", WithOutboundProxy(nil))
		resume()
		waitForEmptyActiveHandles(t, "408 delivered")
		var failure *ManagedCreateError
		if !errors.As(err, &failure) || posts.Load() != 1 {
			t.Fatalf("expected one managed create: %v, requests %d", err, posts.Load())
		}
		if buffered {
			if failure.Admission != ManagedCreateAdmitted || failure.BoxID != "admitted-box" || failure.HTTPStatus != 408 {
				t.Fatalf("lost buffered admission: %+v", failure)
			}
		} else if failure.Admission != ManagedCreateUnknown || !errors.Is(err, context.Canceled) {
			t.Fatalf("late receipt changed cancellation: %+v", failure)
		}
		_ = r.Close()
	}
}

func TestProxyCancellationLeavesAdoptedBoxAlone(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	release := make(chan struct{})
	var reads, mutations atomic.Int32
	peer := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, req *http.Request) {
		if req.Method != http.MethodGet || req.URL.Path != "/v1/boxes/office" {
			mutations.Add(1)
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		if reads.Add(1) == 1 {
			cancel()
			<-release
		}
		_, _ = io.WriteString(w, `{"box_id":"box1","name":"office","privileged":false,"status":"running","created_at":"2026-07-14T00:00:00Z","updated_at":"2026-07-14T00:00:00Z","image":"alpine","cpus":1,"memory_mib":256}`)
	}))
	defer peer.Close()
	r, err := NewRest(BoxliteRestOptions{URL: peer.URL})
	if err != nil {
		t.Fatal(err)
	}
	defer r.Close()
	box, _, err := r.GetOrCreate(ctx, "alpine", WithName("office"))
	close(release)
	if box != nil || !errors.Is(err, context.Canceled) {
		t.Fatalf("expected cancellation before adoption, got %v, %v", box, err)
	}
	waitForEmptyActiveHandles(t, "adopted Box delivered")
	box, created, err := r.GetOrCreate(context.Background(), "alpine", WithName("office"))
	if err != nil || created || box == nil || box.ID() != "box1" {
		t.Fatalf("expected to adopt box1, got %v, created %t, %v", box, created, err)
	}
	defer box.Close()
	if reads.Load() != 2 || mutations.Load() != 0 {
		t.Fatalf("expected two lookups only, got %d reads and %d mutations", reads.Load(), mutations.Load())
	}
}
