//go:build boxlite_runner

package boxlite

import (
	"context"
	"errors"
	"runtime"
	"testing"
	"time"
)

func TestCreateSubmissionPinsRuntimeUntilNativeCall(t *testing.T) {
	ctx := context.Background()
	for name, submit := range map[string]func(*Runtime){
		"Create":       func(r *Runtime) { _, _ = r.Create(ctx, "alpine", WithOutboundProxy(nil)) },
		"GetOrCreate":  func(r *Runtime) { _, _, _ = r.GetOrCreate(ctx, "alpine", WithName("test")) },
		"RunnerCreate": func(r *Runtime) { _, _ = r.RunnerCreate(ctx, "alpine", "restore") },
	} {
		t.Run(name, func(t *testing.T) {
			r, err := NewRest(BoxliteRestOptions{URL: "http://127.0.0.1:1"})
			if err != nil {
				t.Fatal(err)
			}
			defer r.Close()
			// Hold drain initialization between handle lookup and native submission.
			r.drainMu.Lock()
			done := make(chan struct{})
			go func() {
				defer close(done)
				submit(r)
			}()
			deadline := time.Now().Add(5 * time.Second)
			for r.agentMu.TryLock() {
				r.agentMu.Unlock()
				if time.Now().After(deadline) {
					r.drainMu.Unlock()
					t.Fatal("submission did not pin the runtime")
				}
				runtime.Gosched()
			}
			closed := make(chan struct{})
			go func() {
				defer close(closed)
				_ = r.Close()
			}()
			// A waiting writer prevents new readers from acquiring the lock.
			for r.agentMu.TryRLock() {
				r.agentMu.RUnlock()
				if time.Now().After(deadline) {
					r.drainMu.Unlock()
					t.Fatal("Close did not wait for submission")
				}
				runtime.Gosched()
			}
			select {
			case <-r.closing:
				t.Error("runtime closed during submission")
			default:
			}
			r.drainMu.Unlock()
			for _, ch := range []chan struct{}{done, closed} {
				select {
				case <-ch:
				case <-time.After(5 * time.Second):
					t.Fatal("submission or Close stranded")
				}
			}
		})
	}
}

func TestClosedRunnerCreate(t *testing.T) {
	r, err := NewRest(BoxliteRestOptions{URL: "http://127.0.0.1:1"})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := r.RunnerCreate(context.Background(), "alpine", "restore", WithOutboundProxy(nil)); err == nil {
		t.Fatal("Runner adopted an explicit proxy selection")
	}
	if err := r.Close(); err != nil {
		t.Fatal(err)
	}
	if _, err := r.RunnerCreate(context.Background(), "alpine", "restore"); !errors.Is(err, ErrRuntimeClosed) {
		t.Fatalf("closed RunnerCreate passed its handle to C: %v", err)
	}
}
