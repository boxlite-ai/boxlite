// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
)

func TestPrepareFileUploadReusesAndReplacesCancelContext(t *testing.T) {
	firstBox := &sdk.Box{}
	secondBox := &sdk.Box{}
	current := firstBox

	client := &Client{
		homeDir: t.TempDir(),
		boxes:   map[string]*sdk.Box{"box-1": firstBox},
		uploadBoxFetcher: func(context.Context, string) (*sdk.Box, error) {
			return current, nil
		},
	}

	gotBox, firstCtx, err := client.PrepareFileUpload(context.Background(), "box-1")
	if err != nil {
		t.Fatalf("first PrepareFileUpload: %v", err)
	}
	if gotBox != firstBox {
		t.Fatalf("got box %p, want %p", gotBox, firstBox)
	}
	if firstCtx.Err() != nil {
		t.Fatalf("new upload context canceled unexpectedly: %v", firstCtx.Err())
	}

	// Returning a different *sdk.Box handle for the same boxID (e.g., cold-cache
	// race) must reuse the active upload context without canceling it.
	current = secondBox
	gotBox, reusedCtx, err := client.PrepareFileUpload(context.Background(), "box-1")
	if err != nil {
		t.Fatalf("second PrepareFileUpload: %v", err)
	}
	if gotBox != secondBox || reusedCtx != firstCtx {
		t.Fatalf("expected existing upload context to be reused")
	}
	if firstCtx.Err() != nil {
		t.Fatalf("existing upload context must remain live, got %v", firstCtx.Err())
	}
}

func TestConcurrentColdCacheGetBoxAndPrepareFileUpload(t *testing.T) {
	const running = `{"box_id":"native-1","name":"box-1","status":"running","pid":101,"privileged":false,"image":"alpine:latest","cpus":1,"memory_mib":128,"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}`

	t.Run("deterministic late GetBox refill keeps active upload context live", func(t *testing.T) {
		ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
		defer cancel()

		fetching := make(chan struct{})
		release := make(chan struct{})
		var releaseOnce sync.Once
		unblock := func() { releaseOnce.Do(func() { close(release) }) }
		var wg sync.WaitGroup
		defer func() {
			unblock()
			wg.Wait()
		}()

		var reads atomic.Int32
		server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			w.Header().Set("Content-Type", "application/json")
			switch {
			case r.Method == http.MethodGet && (r.URL.Path == "/v1/default/boxes" || r.URL.Path == "/v1/boxes"):
				_, _ = io.WriteString(w, `{"boxes":[`+running+`]}`)
			case r.Method == http.MethodGet:
				if reads.Add(1) == 1 {
					close(fetching)
					select {
					case <-release:
					case <-ctx.Done():
						return
					}
				}
				_, _ = io.WriteString(w, running)
			default:
				w.WriteHeader(http.StatusNotFound)
				_, _ = io.WriteString(w, `{"error":{"code":"not_found","message":"unexpected path"}}`)
			}
		}))
		defer server.Close()

		rt, err := sdk.NewRest(sdk.BoxliteRestOptions{URL: server.URL})
		if err != nil {
			t.Fatal(err)
		}
		client := &Client{
			runtime: rt,
			homeDir: t.TempDir(),
			logger:  slog.New(slog.NewTextHandler(io.Discard, nil)),
			boxes:   make(map[string]*sdk.Box),
		}
		defer client.Close()

		getErrCh := make(chan error, 1)
		wg.Add(1)
		go func() {
			defer wg.Done()
			_, err := client.GetBox(ctx, "box-1")
			getErrCh <- err
		}()

		select {
		case <-fetching:
		case <-ctx.Done():
			t.Fatal("GetBox did not reach cold-cache fetch")
		}

		_, uploadCtx, err := client.PrepareFileUpload(ctx, "box-1")
		if err != nil {
			t.Fatalf("PrepareFileUpload while GetBox in flight: %v", err)
		}

		unblock()

		select {
		case err := <-getErrCh:
			if err != nil {
				t.Fatalf("GetBox late refill failed: %v", err)
			}
		case <-ctx.Done():
			t.Fatal("GetBox did not finish after release")
		}

		if uploadCtx.Err() != nil {
			t.Fatalf("late cold-cache GetBox refill must not cancel active upload context, got %v", uploadCtx.Err())
		}
	})

	t.Run("concurrent cold cache race", func(t *testing.T) {
		server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			w.Header().Set("Content-Type", "application/json")
			switch {
			case r.Method == http.MethodGet && (r.URL.Path == "/v1/default/boxes" || r.URL.Path == "/v1/boxes"):
				_, _ = io.WriteString(w, `{"boxes":[`+running+`]}`)
			case r.Method == http.MethodGet:
				_, _ = io.WriteString(w, running)
			default:
				w.WriteHeader(http.StatusNotFound)
				_, _ = io.WriteString(w, `{"error":{"code":"not_found","message":"unexpected path"}}`)
			}
		}))
		defer server.Close()

		rt, err := sdk.NewRest(sdk.BoxliteRestOptions{URL: server.URL})
		if err != nil {
			t.Fatal(err)
		}
		client := &Client{
			runtime: rt,
			homeDir: t.TempDir(),
			logger:  slog.New(slog.NewTextHandler(io.Discard, nil)),
			boxes:   make(map[string]*sdk.Box),
		}
		defer client.Close()

		const workers = 8
		var wg sync.WaitGroup
		uploadCtxs := make([]context.Context, workers)
		errs := make([]error, workers*2)

		for i := 0; i < workers; i++ {
			wg.Add(2)
			go func(idx int) {
				defer wg.Done()
				_, errs[idx] = client.GetBox(context.Background(), "box-1")
			}(i)
			go func(idx int) {
				defer wg.Done()
				_, ctx, err := client.PrepareFileUpload(context.Background(), "box-1")
				uploadCtxs[idx] = ctx
				errs[workers+idx] = err
			}(i)
		}
		wg.Wait()

		for i, err := range errs {
			if err != nil {
				t.Fatalf("concurrent call %d failed: %v", i, err)
			}
		}
		for i, ctx := range uploadCtxs {
			if ctx == nil || ctx.Err() != nil {
				t.Fatalf("upload context %d was canceled during concurrent cold cache fill: %v", i, ctx)
			}
			if ctx != uploadCtxs[0] {
				t.Fatalf("expected all concurrent PrepareFileUpload calls to share one upload context")
			}
		}
	})
}

func TestPrepareFileUploadRejectsFetchErrorAndShutdown(t *testing.T) {
	t.Run("fetch error registers nothing", func(t *testing.T) {
		boom := errors.New("boom")
		client := &Client{
			homeDir: t.TempDir(),
			boxes:   make(map[string]*sdk.Box),
			uploadBoxFetcher: func(context.Context, string) (*sdk.Box, error) {
				return nil, boom
			},
		}
		_, _, err := client.PrepareFileUpload(context.Background(), "box-1")
		if !errors.Is(err, boom) {
			t.Fatalf("got %v, want %v", err, boom)
		}
		if len(client.uploadCancels) != 0 {
			t.Fatalf("expected no uploadCancels registered, got %d", len(client.uploadCancels))
		}
	})

	t.Run("closed admissions rejects without registering", func(t *testing.T) {
		bx := &sdk.Box{}
		client := &Client{
			homeDir:                t.TempDir(),
			boxes:                  map[string]*sdk.Box{"box-1": bx},
			uploadAdmissionsClosed: true,
			uploadBoxFetcher: func(context.Context, string) (*sdk.Box, error) {
				return bx, nil
			},
		}
		_, _, err := client.PrepareFileUpload(context.Background(), "box-1")
		if !sdk.IsStopped(err) {
			t.Fatalf("expected sdk.IsStopped, got %v", err)
		}
		if len(client.uploadCancels) != 0 {
			t.Fatalf("expected no uploadCancels registered, got %d", len(client.uploadCancels))
		}
	})
}

func TestUploadContextCanceledOnLifecycleAndShutdown(t *testing.T) {
	newClientWithCancels := func(t *testing.T) (*Client, *sdk.Box, context.Context, context.Context) {
		t.Helper()
		bx1, bx2 := &sdk.Box{}, &sdk.Box{}
		client := &Client{
			homeDir: t.TempDir(),
			boxes:   map[string]*sdk.Box{"box-1": bx1, "box-2": bx2},
			uploadBoxFetcher: func(_ context.Context, boxID string) (*sdk.Box, error) {
				if boxID == "box-1" {
					return bx1, nil
				}
				return bx2, nil
			},
		}
		_, ctx1, err := client.PrepareFileUpload(context.Background(), "box-1")
		if err != nil {
			t.Fatal(err)
		}
		_, ctx2, err := client.PrepareFileUpload(context.Background(), "box-2")
		if err != nil {
			t.Fatal(err)
		}
		return client, bx1, ctx1, ctx2
	}

	t.Run("evictBox cancels only when stale handle matches", func(t *testing.T) {
		client, bx1, ctx1, ctx2 := newClientWithCancels(t)

		client.evictBox("box-1", &sdk.Box{})
		if ctx1.Err() != nil {
			t.Fatalf("mismatched stale handle must not cancel upload context")
		}

		client.evictBox("box-1", bx1)
		if !errors.Is(ctx1.Err(), context.Canceled) {
			t.Fatalf("evictBox must cancel matching upload context, got %v", ctx1.Err())
		}
		if ctx2.Err() != nil {
			t.Fatalf("unrelated box upload context must stay live")
		}
	})

	t.Run("forgetBox cancels only the named box", func(t *testing.T) {
		client, _, ctx1, ctx2 := newClientWithCancels(t)

		client.forgetBox("box-1")
		if !errors.Is(ctx1.Err(), context.Canceled) {
			t.Fatalf("forgetBox must cancel upload context, got %v", ctx1.Err())
		}
		if ctx2.Err() != nil {
			t.Fatalf("unrelated box upload context must stay live")
		}
	})

	t.Run("closeUploadAdmissionsLocked cancels all and closes admissions", func(t *testing.T) {
		client, _, ctx1, ctx2 := newClientWithCancels(t)

		client.mu.Lock()
		client.closeUploadAdmissionsLocked()
		client.mu.Unlock()

		if !errors.Is(ctx1.Err(), context.Canceled) || !errors.Is(ctx2.Err(), context.Canceled) {
			t.Fatalf("all upload contexts must be canceled on close")
		}
		if !client.uploadAdmissionsClosed {
			t.Fatalf("uploadAdmissionsClosed must be set")
		}
		if len(client.uploadCancels) != 0 {
			t.Fatalf("all uploadCancels must be removed, got %d", len(client.uploadCancels))
		}
	})
}

func TestUploadCancelOnExplicitLifecycleOperations(t *testing.T) {
	t.Run("Stop, checkpoint recovery Remove, Destroy, and Close", func(t *testing.T) {
		useVolumeMountBasePath(t, t.TempDir())
		var boxExists atomic.Bool
		boxExists.Store(true)

		server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			w.Header().Set("Content-Type", "application/json")
			switch {
			case r.Method == http.MethodGet && (r.URL.Path == "/v1/default/boxes" || r.URL.Path == "/v1/boxes"):
				if !boxExists.Load() {
					_, _ = io.WriteString(w, `{"boxes":[]}`)
					return
				}
				_, _ = io.WriteString(w, `{"boxes":[`+checkpointWireBox("native-1", "box-1", "running", "alpine:latest")+`]}`)
			case r.Method == http.MethodGet:
				if !boxExists.Load() {
					w.WriteHeader(http.StatusNotFound)
					_, _ = io.WriteString(w, `{"error":{"code":"not_found","message":"missing"}}`)
					return
				}
				_, _ = io.WriteString(w, checkpointWireBox("native-1", "box-1", "running", "alpine:latest"))
			case r.Method == http.MethodPost && filepath.Base(r.URL.Path) == "stop":
				w.WriteHeader(http.StatusOK)
				_, _ = io.WriteString(w, checkpointWireBox("native-1", "box-1", "stopped", "alpine:latest"))
			case r.Method == http.MethodDelete:
				boxExists.Store(false)
				w.WriteHeader(http.StatusNoContent)
			default:
				w.WriteHeader(http.StatusNotFound)
				_, _ = io.WriteString(w, `{"error":{"code":"not_found","message":"unexpected path"}}`)
			}
		}))
		defer server.Close()

		rt, err := sdk.NewRest(sdk.BoxliteRestOptions{URL: server.URL})
		if err != nil {
			t.Fatal(err)
		}
		client := &Client{
			runtime:       rt,
			homeDir:       t.TempDir(),
			testAgentRoot: t.TempDir(),
			logger:        slog.New(slog.NewTextHandler(io.Discard, nil)),
			boxes:         make(map[string]*sdk.Box),
		}
		defer client.Close()

		// 1. checkpoint recovery Remove
		_, ctxRemove, err := client.PrepareFileUpload(context.Background(), "box-1")
		if err != nil {
			t.Fatalf("PrepareFileUpload: %v", err)
		}
		recovery := nativeCheckpointRecovery{client: client, target: "box-1"}
		if err := recovery.Remove(context.Background(), "native-other"); err != nil {
			t.Fatalf("Remove non-matching nativeID: %v", err)
		}
		if ctxRemove.Err() != nil {
			t.Fatalf("Remove for non-matching nativeID must not cancel upload context")
		}
		if err := recovery.Remove(context.Background(), "native-1"); err != nil {
			t.Fatalf("Remove matching nativeID: %v", err)
		}
		if !errors.Is(ctxRemove.Err(), context.Canceled) {
			t.Fatalf("Remove for matching nativeID must cancel upload context, got %v", ctxRemove.Err())
		}

		// 2. Stop
		boxExists.Store(true)
		_, ctxStop, err := client.PrepareFileUpload(context.Background(), "box-1")
		if err != nil {
			t.Fatalf("re-PrepareFileUpload: %v", err)
		}
		if err := client.Stop(context.Background(), "box-1", false); err != nil {
			t.Fatalf("Stop: %v", err)
		}
		if !errors.Is(ctxStop.Err(), context.Canceled) {
			t.Fatalf("Stop must cancel upload context, got %v", ctxStop.Err())
		}

		// 3. Destroy
		_, ctxDestroy, err := client.PrepareFileUpload(context.Background(), "box-1")
		if err != nil {
			t.Fatalf("PrepareFileUpload before Destroy: %v", err)
		}
		if err := client.Destroy(context.Background(), "box-1"); err != nil {
			t.Fatalf("Destroy: %v", err)
		}
		if !errors.Is(ctxDestroy.Err(), context.Canceled) {
			t.Fatalf("Destroy must cancel upload context, got %v", ctxDestroy.Err())
		}

		// 4. Close
		boxExists.Store(true)
		_, ctxClose, err := client.PrepareFileUpload(context.Background(), "box-1")
		if err != nil {
			t.Fatalf("PrepareFileUpload before Close: %v", err)
		}
		if err := client.Close(); err != nil {
			t.Fatalf("Close: %v", err)
		}
		if !errors.Is(ctxClose.Err(), context.Canceled) {
			t.Fatalf("Close must cancel upload context, got %v", ctxClose.Err())
		}
		if _, _, err := client.PrepareFileUpload(context.Background(), "box-1"); !sdk.IsStopped(err) {
			t.Fatalf("PrepareFileUpload must reject new admissions after Close with ErrStopped, got %v", err)
		}
	})

	t.Run("ImportBox cancels existing upload context", func(t *testing.T) {
		var present atomic.Bool
		present.Store(true)

		client := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
			w.Header().Set("Content-Type", "application/json")
			switch {
			case r.URL.Path == "/v1/config":
				_, _ = io.WriteString(w, `{"capabilities":{"import_enabled":true}}`)
			case r.Method == http.MethodPost && r.URL.Path == "/v1/boxes/import":
				present.Store(true)
				_, _ = io.WriteString(w, checkpointWireBox("native-2", "box-1", "stopped", "alpine:latest"))
			case r.Method == http.MethodGet && (r.URL.Path == "/v1/default/boxes" || r.URL.Path == "/v1/boxes"):
				if !present.Load() {
					_, _ = io.WriteString(w, `{"boxes":[]}`)
					return
				}
				_, _ = io.WriteString(w, `{"boxes":[`+checkpointWireBox("native-1", "box-1", "running", "alpine:latest")+`]}`)
			case r.Method == http.MethodGet:
				if !present.Load() {
					w.WriteHeader(http.StatusNotFound)
					_, _ = io.WriteString(w, `{"error":{"code":"not_found","message":"missing"}}`)
					return
				}
				_, _ = io.WriteString(w, checkpointWireBox("native-1", "box-1", "running", "alpine:latest"))
			default:
				w.WriteHeader(http.StatusNotFound)
				_, _ = io.WriteString(w, `{"error":{"code":"not_found","message":"unexpected path"}}`)
			}
		})

		_, ctxBeforeImport, err := client.PrepareFileUpload(context.Background(), "box-1")
		if err != nil {
			t.Fatalf("PrepareFileUpload: %v", err)
		}

		// Simulate box disappearing before ImportBox runs.
		present.Store(false)
		archivePath := filepath.Join(t.TempDir(), "box.tar")
		if err := os.WriteFile(archivePath, []byte("archive"), 0o600); err != nil {
			t.Fatal(err)
		}
		if err := client.ImportBox(context.Background(), "box-1", archivePath); err != nil {
			t.Fatalf("ImportBox: %v", err)
		}
		if !errors.Is(ctxBeforeImport.Err(), context.Canceled) {
			t.Fatalf("ImportBox must cancel previous upload context, got %v", ctxBeforeImport.Err())
		}
	})

	t.Run("Shutdown cancels active upload contexts and closes admissions", func(t *testing.T) {
		server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			w.Header().Set("Content-Type", "application/json")
			switch {
			case r.Method == http.MethodGet && (r.URL.Path == "/v1/default/boxes" || r.URL.Path == "/v1/boxes"):
				_, _ = io.WriteString(w, `{"boxes":[`+checkpointWireBox("native-1", "box-1", "running", "alpine:latest")+`]}`)
			case r.Method == http.MethodGet:
				_, _ = io.WriteString(w, checkpointWireBox("native-1", "box-1", "running", "alpine:latest"))
			case r.Method == http.MethodPost && r.URL.Path == "/v1/shutdown":
				w.WriteHeader(http.StatusOK)
				_, _ = io.WriteString(w, `{}`)
			default:
				w.WriteHeader(http.StatusNoContent)
			}
		}))
		defer server.Close()

		rt, err := sdk.NewRest(sdk.BoxliteRestOptions{URL: server.URL})
		if err != nil {
			t.Fatal(err)
		}
		client := &Client{
			runtime:       rt,
			homeDir:       t.TempDir(),
			testAgentRoot: t.TempDir(),
			logger:        slog.New(slog.NewTextHandler(io.Discard, nil)),
			boxes:         make(map[string]*sdk.Box),
		}
		defer client.Close()

		_, ctxBeforeShutdown, err := client.PrepareFileUpload(context.Background(), "box-1")
		if err != nil {
			t.Fatalf("PrepareFileUpload: %v", err)
		}
		_ = client.Shutdown(context.Background(), 0)
		if !errors.Is(ctxBeforeShutdown.Err(), context.Canceled) {
			t.Fatalf("Shutdown must cancel upload context, got %v", ctxBeforeShutdown.Err())
		}
		if _, _, err := client.PrepareFileUpload(context.Background(), "box-1"); !sdk.IsStopped(err) {
			t.Fatalf("PrepareFileUpload after Shutdown: got %v, want sdk.IsStopped", err)
		}
	})
}

func TestPrepareFileUploadSerializesWithCheckpointOperations(t *testing.T) {
	t.Run("waits for active checkpoint target lease", func(t *testing.T) {
		bx := &sdk.Box{}
		var fetches atomic.Int32
		client := &Client{
			homeDir: t.TempDir(),
			boxes:   map[string]*sdk.Box{"box-1": bx},
			uploadBoxFetcher: func(context.Context, string) (*sdk.Box, error) {
				fetches.Add(1)
				return bx, nil
			},
		}

		lease, err := client.checkpointOperations().Lock(context.Background(), "box-1")
		if err != nil {
			t.Fatal(err)
		}
		defer lease.Close()

		shortCtx, cancel := context.WithTimeout(context.Background(), 60*time.Millisecond)
		defer cancel()
		if _, _, err := client.PrepareFileUpload(shortCtx, "box-1"); !errors.Is(err, context.DeadlineExceeded) {
			t.Fatalf("expected deadline exceeded while checkpoint lock held, got %v", err)
		}
		if fetches.Load() != 0 {
			t.Fatalf("PrepareFileUpload must not fetch box before acquiring checkpoint lock")
		}

		done := make(chan error, 1)
		go func() {
			_, uploadCtx, err := client.PrepareFileUpload(context.Background(), "box-1")
			if err == nil && uploadCtx.Err() != nil {
				err = uploadCtx.Err()
			}
			done <- err
		}()

		select {
		case err := <-done:
			t.Fatalf("PrepareFileUpload finished while checkpoint lease was held: %v", err)
		case <-time.After(40 * time.Millisecond):
		}

		if err := lease.Close(); err != nil {
			t.Fatal(err)
		}

		select {
		case err := <-done:
			if err != nil {
				t.Fatalf("PrepareFileUpload after lease release: %v", err)
			}
		case <-time.After(time.Second):
			t.Fatal("PrepareFileUpload did not resume after checkpoint lease release")
		}
	})

	t.Run("rejects unfinished checkpoint operation via CheckIdle", func(t *testing.T) {
		bx := &sdk.Box{}
		var fetches atomic.Int32
		home := t.TempDir()
		client := &Client{
			homeDir: home,
			boxes:   map[string]*sdk.Box{"box-1": bx},
			uploadBoxFetcher: func(context.Context, string) (*sdk.Box, error) {
				fetches.Add(1)
				return bx, nil
			},
		}

		opsRoot := client.checkpointOperations().Root
		if err := os.MkdirAll(opsRoot, 0700); err != nil {
			t.Fatal(err)
		}
		sum := sha256.Sum256([]byte("box-1"))
		recordPath := filepath.Join(opsRoot, hex.EncodeToString(sum[:])+".json")
		record := `{"version":1,"request":{"operationId":"11111111-1111-4111-8111-111111111111","targetSequence":1,"targetBoxId":"box-1","mode":"recover","archive":{"checkpointId":"22222222-2222-4222-8222-222222222222","exportJobId":"33333333-3333-4333-8333-833333333333","sourceBoxId":"box-0","arcPath":"checkpoints/op-1.boxlite","sizeBytes":128,"sha256":"0000000000000000000000000000000000000000000000000000000000000000","pinnedImage":"alpine@sha256:0000000000000000000000000000000000000000000000000000000000000000"},"platformEnv":{"BOXLITE_BOX_ID":"box-1"}},"stage":"removing"}`
		if err := os.WriteFile(recordPath, []byte(record), 0600); err != nil {
			t.Fatal(err)
		}

		_, _, err := client.PrepareFileUpload(context.Background(), "box-1")
		if err == nil || !strings.Contains(err.Error(), "unfinished checkpoint operation") {
			t.Fatalf("expected unfinished checkpoint operation error, got %v", err)
		}
		if fetches.Load() != 0 {
			t.Fatalf("PrepareFileUpload must not fetch box when checkpoint operation is not idle")
		}
	})
}

func TestPrepareFileUploadRejectsClosedAdmissionsWithoutFetching(t *testing.T) {
	var fetches atomic.Int32
	client := &Client{
		homeDir:                t.TempDir(),
		uploadAdmissionsClosed: true,
		uploadBoxFetcher: func(context.Context, string) (*sdk.Box, error) {
			fetches.Add(1)
			return &sdk.Box{}, nil
		},
	}

	_, _, err := client.PrepareFileUpload(context.Background(), "box-1")
	if !sdk.IsStopped(err) {
		t.Fatalf("expected sdk.IsStopped error when upload admissions are closed, got %v", err)
	}
	if fetches.Load() != 0 {
		t.Fatalf("PrepareFileUpload must not fetch box when upload admissions are closed, got %d fetches", fetches.Load())
	}
}

func TestPrepareFileUploadRejectsStoppedBoxWithoutLeakingHandles(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		switch {
		case r.Method == http.MethodGet && (r.URL.Path == "/v1/default/boxes" || r.URL.Path == "/v1/boxes"):
			_, _ = io.WriteString(w, `{"boxes":[`+checkpointWireBox("native-1", "box-1", "stopped", "alpine:latest")+`]}`)
		case r.Method == http.MethodGet:
			_, _ = io.WriteString(w, checkpointWireBox("native-1", "box-1", "stopped", "alpine:latest"))
		default:
			w.WriteHeader(http.StatusNotFound)
			_, _ = io.WriteString(w, `{"error":{"code":"not_found","message":"unexpected path"}}`)
		}
	}))
	defer server.Close()

	rt, err := sdk.NewRest(sdk.BoxliteRestOptions{URL: server.URL})
	if err != nil {
		t.Fatal(err)
	}
	client := &Client{
		runtime: rt,
		homeDir: t.TempDir(),
		logger:  slog.New(slog.NewTextHandler(io.Discard, nil)),
		boxes:   make(map[string]*sdk.Box),
	}
	defer client.Close()

	for attempt := 1; attempt <= 2; attempt++ {
		_, _, err := client.PrepareFileUpload(context.Background(), "box-1")
		if !sdk.IsStopped(err) {
			t.Fatalf("attempt %d: expected sdk.IsStopped error for stopped box, got %v", attempt, err)
		}
	}

	client.mu.RLock()
	defer client.mu.RUnlock()
	if len(client.uploadCancels) != 0 {
		t.Fatalf("expected no uploadCancels registered for stopped box, got %d", len(client.uploadCancels))
	}
	if len(client.boxes) != 0 {
		t.Fatalf("expected no box handles cached for stopped box, got %d", len(client.boxes))
	}
}

func TestPrepareFileUploadCancelsStaleOnStoppedButPreservesPaused(t *testing.T) {
	t.Run("stopped VM cancels stale upload context without evicting handle", func(t *testing.T) {
		var status atomic.Value
		status.Store("running")
		server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			w.Header().Set("Content-Type", "application/json")
			curStatus := status.Load().(string)
			switch {
			case r.Method == http.MethodGet && (r.URL.Path == "/v1/default/boxes" || r.URL.Path == "/v1/boxes"):
				_, _ = io.WriteString(w, `{"boxes":[`+checkpointWireBox("native-1", "box-1", curStatus, "alpine:latest")+`]}`)
			case r.Method == http.MethodGet:
				_, _ = io.WriteString(w, checkpointWireBox("native-1", "box-1", curStatus, "alpine:latest"))
			default:
				w.WriteHeader(http.StatusNotFound)
				_, _ = io.WriteString(w, `{"error":{"code":"not_found","message":"unexpected path"}}`)
			}
		}))
		defer server.Close()

		rt, err := sdk.NewRest(sdk.BoxliteRestOptions{URL: server.URL})
		if err != nil {
			t.Fatal(err)
		}
		client := &Client{
			runtime:       rt,
			homeDir:       t.TempDir(),
			testAgentRoot: t.TempDir(),
			logger:        slog.New(slog.NewTextHandler(io.Discard, nil)),
			boxes:         make(map[string]*sdk.Box),
		}
		defer client.Close()

		bx, uploadCtx, err := client.PrepareFileUpload(context.Background(), "box-1")
		if err != nil {
			t.Fatalf("initial PrepareFileUpload: %v", err)
		}

		status.Store("stopped")
		if _, _, err := client.PrepareFileUpload(context.Background(), "box-1"); !sdk.IsStopped(err) {
			t.Fatalf("PrepareFileUpload on stopped box: got %v, want sdk.IsStopped", err)
		}
		if !errors.Is(uploadCtx.Err(), context.Canceled) {
			t.Fatalf("stale upload context must be canceled when VM stops, got %v", uploadCtx.Err())
		}
		client.mu.RLock()
		cached := client.boxes["box-1"]
		client.mu.RUnlock()
		if cached != bx {
			t.Fatalf("client.boxes[box-1] = %p, want %p (must not evict handle)", cached, bx)
		}
	})

	t.Run("paused VM rejects new admission without canceling existing context", func(t *testing.T) {
		var status atomic.Value
		status.Store("running")
		server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			w.Header().Set("Content-Type", "application/json")
			curStatus := status.Load().(string)
			switch {
			case r.Method == http.MethodGet && (r.URL.Path == "/v1/default/boxes" || r.URL.Path == "/v1/boxes"):
				_, _ = io.WriteString(w, `{"boxes":[`+checkpointWireBox("native-1", "box-1", curStatus, "alpine:latest")+`]}`)
			case r.Method == http.MethodGet:
				_, _ = io.WriteString(w, checkpointWireBox("native-1", "box-1", curStatus, "alpine:latest"))
			default:
				w.WriteHeader(http.StatusNotFound)
				_, _ = io.WriteString(w, `{"error":{"code":"not_found","message":"unexpected path"}}`)
			}
		}))
		defer server.Close()

		rt, err := sdk.NewRest(sdk.BoxliteRestOptions{URL: server.URL})
		if err != nil {
			t.Fatal(err)
		}
		client := &Client{
			runtime:       rt,
			homeDir:       t.TempDir(),
			testAgentRoot: t.TempDir(),
			logger:        slog.New(slog.NewTextHandler(io.Discard, nil)),
			boxes:         make(map[string]*sdk.Box),
		}
		defer client.Close()

		_, uploadCtx, err := client.PrepareFileUpload(context.Background(), "box-1")
		if err != nil {
			t.Fatalf("initial PrepareFileUpload: %v", err)
		}

		status.Store("paused")
		if _, _, err := client.PrepareFileUpload(context.Background(), "box-1"); !sdk.IsStopped(err) {
			t.Fatalf("PrepareFileUpload on paused box: got %v, want sdk.IsStopped", err)
		}
		if uploadCtx.Err() != nil {
			t.Fatalf("existing upload context must remain live when VM is temporarily paused, got %v", uploadCtx.Err())
		}
	})
}

type lockWaitSignalContext struct {
	context.Context
	once    sync.Once
	waiting chan struct{}
}

func newLockWaitSignalContext(parent context.Context) *lockWaitSignalContext {
	return &lockWaitSignalContext{
		Context: parent,
		waiting: make(chan struct{}),
	}
}

func (c *lockWaitSignalContext) Done() <-chan struct{} {
	c.once.Do(func() { close(c.waiting) })
	return c.Context.Done()
}

func TestPrepareFileUploadRejectsShutdownAfterCheckpointLockWait(t *testing.T) {
	t.Run("client close", func(t *testing.T) {
		var boxInfoCalls atomic.Int32
		server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			boxInfoCalls.Add(1)
			w.Header().Set("Content-Type", "application/json")
			_, _ = io.WriteString(w, checkpointWireBox("native-1", "box-1", "running", "alpine:latest"))
		}))
		defer server.Close()

		rt, err := sdk.NewRest(sdk.BoxliteRestOptions{URL: server.URL})
		if err != nil {
			t.Fatal(err)
		}
		client := &Client{
			runtime:       rt,
			homeDir:       t.TempDir(),
			testAgentRoot: t.TempDir(),
			logger:        slog.New(slog.NewTextHandler(io.Discard, nil)),
			boxes:         make(map[string]*sdk.Box),
		}

		lease, err := client.checkpointOperations().Lock(context.Background(), "box-1")
		if err != nil {
			t.Fatal(err)
		}
		defer lease.Close()

		ctx := newLockWaitSignalContext(context.Background())
		errCh := make(chan error, 1)
		go func() {
			_, _, err := client.PrepareFileUpload(ctx, "box-1")
			errCh <- err
		}()

		select {
		case err := <-errCh:
			t.Fatalf("PrepareFileUpload returned before checkpoint lock wait: %v", err)
		case <-ctx.waiting:
		case <-time.After(time.Second):
			t.Fatal("PrepareFileUpload did not enter checkpoint lock wait")
		}

		if err := client.Close(); err != nil {
			t.Fatalf("client.Close: %v", err)
		}
		if err := lease.Close(); err != nil {
			t.Fatalf("lease.Close: %v", err)
		}

		select {
		case err := <-errCh:
			if !sdk.IsStopped(err) {
				t.Fatalf("PrepareFileUpload after Close while waiting on checkpoint lock: got %v, want sdk.IsStopped", err)
			}
		case <-time.After(time.Second):
			t.Fatal("PrepareFileUpload did not finish after checkpoint lock release")
		}

		if boxInfoCalls.Load() != 0 {
			t.Fatalf("nativeBoxInfo/fetchBox must not be called when runner closed during lock wait, got %d HTTP calls", boxInfoCalls.Load())
		}
	})

	t.Run("uploadBoxFetcher count", func(t *testing.T) {
		var fetchCalls atomic.Int32
		box := &sdk.Box{}
		client := &Client{
			homeDir: t.TempDir(),
			boxes:   map[string]*sdk.Box{"box-1": box},
			uploadBoxFetcher: func(context.Context, string) (*sdk.Box, error) {
				fetchCalls.Add(1)
				return box, nil
			},
		}

		lease, err := client.checkpointOperations().Lock(context.Background(), "box-1")
		if err != nil {
			t.Fatal(err)
		}
		defer lease.Close()

		ctx := newLockWaitSignalContext(context.Background())
		errCh := make(chan error, 1)
		go func() {
			_, _, err := client.PrepareFileUpload(ctx, "box-1")
			errCh <- err
		}()

		select {
		case err := <-errCh:
			t.Fatalf("PrepareFileUpload returned before checkpoint lock wait: %v", err)
		case <-ctx.waiting:
		case <-time.After(time.Second):
			t.Fatal("PrepareFileUpload did not enter checkpoint lock wait")
		}

		client.mu.Lock()
		client.uploadAdmissionsClosed = true
		client.mu.Unlock()

		if err := lease.Close(); err != nil {
			t.Fatalf("lease.Close: %v", err)
		}

		select {
		case err := <-errCh:
			if !sdk.IsStopped(err) {
				t.Fatalf("PrepareFileUpload after uploadAdmissionsClosed while waiting on checkpoint lock: got %v, want sdk.IsStopped", err)
			}
		case <-time.After(time.Second):
			t.Fatal("PrepareFileUpload did not finish after checkpoint lock release")
		}

		if fetchCalls.Load() != 0 {
			t.Fatalf("uploadBoxFetcher must not be called when runner closed during lock wait, got %d calls", fetchCalls.Load())
		}
	})
}
