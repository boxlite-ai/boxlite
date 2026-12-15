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
	"github.com/boxlite-ai/runner/pkg/api/dto"
)

func TestPrepareFileUploadCreatesReusesAndReplacesIncarnation(t *testing.T) {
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

	gotBox, firstInc, err := client.PrepareFileUpload(context.Background(), "box-1")
	if err != nil {
		t.Fatalf("first PrepareFileUpload: %v", err)
	}
	if gotBox != firstBox {
		t.Fatalf("got box %p, want %p", gotBox, firstBox)
	}
	if firstInc.Context().Err() != nil {
		t.Fatalf("new incarnation context canceled unexpectedly: %v", firstInc.Context().Err())
	}

	gotBox, reusedInc, err := client.PrepareFileUpload(context.Background(), "box-1")
	if err != nil {
		t.Fatalf("second PrepareFileUpload: %v", err)
	}
	if gotBox != firstBox || reusedInc != firstInc {
		t.Fatalf("expected existing incarnation to be reused for same handle")
	}

	current = secondBox
	client.mu.Lock()
	client.boxes["box-1"] = secondBox
	client.mu.Unlock()

	gotBox, secondInc, err := client.PrepareFileUpload(context.Background(), "box-1")
	if err != nil {
		t.Fatalf("replacement PrepareFileUpload: %v", err)
	}
	if gotBox != secondBox || secondInc == firstInc {
		t.Fatalf("expected a new incarnation for replacement box handle")
	}
	if !errors.Is(firstInc.Context().Err(), context.Canceled) {
		t.Fatalf("replaced incarnation must be canceled, got %v", firstInc.Context().Err())
	}
	if secondInc.Context().Err() != nil {
		t.Fatalf("replacement incarnation must be live, got %v", secondInc.Context().Err())
	}
}

func TestUploadLeaseOnCacheReplacement(t *testing.T) {
	const running = `{"box_id":"native-1","name":"box-1","status":"running","pid":101,"privileged":false,"image":"alpine:latest","cpus":1,"memory_mib":128,"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}`
	imported := checkpointWireBox("native-2", "box-1", "stopped", "alpine:latest")
	for _, scenario := range []string{"create replay", "require existing", "late refill", "import after disappearance"} {
		t.Run(scenario, func(t *testing.T) {
			// On failure, unblock the delayed GET and join the caller before
			// test cleanup closes any SDK handle or the runtime.
			var worker sync.WaitGroup
			defer worker.Wait()
			ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
			defer cancel()
			fetching, release := make(chan struct{}), make(chan struct{})
			var reads atomic.Int32
			var disappeared atomic.Bool
			client := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
				w.Header().Set("Content-Type", "application/json")
				switch {
				case r.URL.Path == "/v1/config":
					_, _ = io.WriteString(w, `{"capabilities":{"import_enabled":true}}`)
				case r.Method == http.MethodPost && r.URL.Path == "/v1/boxes/import":
					_, _ = io.WriteString(w, imported)
				case r.Method == http.MethodPost && r.URL.Path == "/v1/boxes/native-1/start":
					_, _ = io.WriteString(w, running)
				case r.Method == http.MethodGet:
					first := reads.Add(1) == 1
					if first && scenario == "late refill" {
						close(fetching)
						select {
						case <-release:
						case <-ctx.Done():
							return
						}
					}
					if disappeared.Load() && scenario == "import after disappearance" {
						http.Error(w, `{"error":{"code":"not_found","message":"missing"}}`, http.StatusNotFound)
						return
					}
					_, _ = io.WriteString(w, running)
				default:
					http.Error(w, "unexpected request", http.StatusBadRequest)
				}
			})
			archive := filepath.Join(client.homeDir, "box.boxlite")
			if scenario == "import after disappearance" {
				if err := os.WriteFile(archive, []byte("archive"), 0600); err != nil {
					t.Fatal(err)
				}
			}
			var replaceErr error
			done := make(chan struct{})
			replace := func() {
				defer close(done)
				switch scenario {
				case "late refill":
					_, replaceErr = client.GetBox(ctx, "box-1")
				case "import after disappearance":
					replaceErr = client.ImportBox(ctx, "box-1", archive)
				default:
					outbound, skip := false, scenario == "create replay"
					_, _, replaceErr = client.Create(ctx, dto.CreateBoxDTO{
						Id: "box-1", Image: "alpine:latest", OutboundEnabled: &outbound,
						RequireExisting: scenario == "require existing", SkipStart: &skip,
					})
				}
			}
			if scenario == "late refill" {
				// Miss before Prepare, but publish the fetched handle after admission.
				worker.Go(replace)
				select {
				case <-fetching:
				case <-done:
					t.Fatalf("GetBox returned before cache miss: %v", replaceErr)
				case <-ctx.Done():
					t.Fatal(ctx.Err())
				}
			}
			old, lease, err := client.PrepareFileUpload(ctx, "box-1")
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { _ = old.Close() })
			func() {
				unlock := lease.LockCommit()
				defer unlock()
				if scenario == "late refill" {
					close(release)
				} else {
					disappeared.Store(true)
					worker.Go(replace)
				}
				waitForUploadRevocation(t, ctx, lease, done)
			}()
			select {
			case <-done:
				if replaceErr != nil {
					t.Fatal(replaceErr)
				}
			case <-ctx.Done():
				t.Fatal(ctx.Err())
			}
			current := client.boxes["box-1"]
			if current == nil || current == old {
				t.Fatal("expected a replacement handle")
			}
			if !errors.Is(lease.Context().Err(), context.Canceled) {
				t.Fatalf("old lease still live after replacement %s -> %s, before another Prepare", old.ID(), current.ID())
			}
		})
	}
}

// A pending writer excludes new readers. Wait for that point rather than
// assuming the SDK round trip finishes within a fixed delay.
func waitForUploadRevocation(t *testing.T, ctx context.Context, lease *UploadIncarnation, done <-chan struct{}) {
	t.Helper()
	poll := time.NewTicker(time.Millisecond)
	defer poll.Stop()
	for lease.commit.TryRLock() {
		lease.commit.RUnlock()
		select {
		case <-done:
			t.Error("replacement returned during commit")
			return
		case <-ctx.Done():
			t.Fatal(ctx.Err())
		case <-poll.C:
		}
	}
	if lease.Context().Err() != nil {
		t.Error("lease canceled before commit completed")
	}
}

func TestPrepareFileUploadRejectsFetchErrorBoxChangeAndShutdown(t *testing.T) {
	t.Run("box fetch failure does not register incarnation", func(t *testing.T) {
		bx := &sdk.Box{}
		wantErr := &sdk.Error{Code: sdk.ErrNotFound, Message: "box not found"}
		client := &Client{
			homeDir: t.TempDir(),
			boxes:   map[string]*sdk.Box{"box-1": bx},
			uploadBoxFetcher: func(context.Context, string) (*sdk.Box, error) {
				return nil, wantErr
			},
		}

		_, _, err := client.PrepareFileUpload(context.Background(), "box-1")
		if !errors.Is(err, wantErr) {
			t.Fatalf("got err %v, want %v", err, wantErr)
		}
		if len(client.uploadIncarnations) != 0 {
			t.Fatalf("expected no incarnations registered, got %d", len(client.uploadIncarnations))
		}
	})

	t.Run("box replaced during handle fetch returns stopped", func(t *testing.T) {
		bx := &sdk.Box{}
		replacement := &sdk.Box{}
		var client *Client
		client = &Client{
			homeDir: t.TempDir(),
			boxes:   map[string]*sdk.Box{"box-1": bx},
			uploadBoxFetcher: func(context.Context, string) (*sdk.Box, error) {
				client.mu.Lock()
				client.boxes["box-1"] = replacement
				client.mu.Unlock()
				return bx, nil
			},
		}

		_, _, err := client.PrepareFileUpload(context.Background(), "box-1")
		var sdkErr *sdk.Error
		if !errors.As(err, &sdkErr) || sdkErr.Code != sdk.ErrStopped {
			t.Fatalf("got err %v, want sdk.ErrStopped", err)
		}
		if len(client.uploadIncarnations) != 0 {
			t.Fatalf("expected no incarnations registered, got %d", len(client.uploadIncarnations))
		}
	})

	t.Run("runner shutting down rejects new admissions", func(t *testing.T) {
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
		var sdkErr *sdk.Error
		if !errors.As(err, &sdkErr) || sdkErr.Code != sdk.ErrStopped {
			t.Fatalf("got err %v, want sdk.ErrStopped", err)
		}
	})
}

func TestUploadIncarnationRevokedOnLifecycleAndClose(t *testing.T) {
	newClientWithIncarnations := func(t *testing.T) (*Client, *sdk.Box, *UploadIncarnation, *UploadIncarnation) {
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
		_, inc1, err := client.PrepareFileUpload(context.Background(), "box-1")
		if err != nil {
			t.Fatal(err)
		}
		_, inc2, err := client.PrepareFileUpload(context.Background(), "box-2")
		if err != nil {
			t.Fatal(err)
		}
		return client, bx1, inc1, inc2
	}

	t.Run("evictBox revokes only when stale handle matches", func(t *testing.T) {
		client, bx1, inc1, inc2 := newClientWithIncarnations(t)

		client.evictBox("box-1", &sdk.Box{})
		if inc1.Context().Err() != nil {
			t.Fatalf("mismatched stale handle must not revoke incarnation")
		}

		client.evictBox("box-1", bx1)
		if !errors.Is(inc1.Context().Err(), context.Canceled) {
			t.Fatalf("evictBox must revoke matching incarnation, got %v", inc1.Context().Err())
		}
		if inc2.Context().Err() != nil {
			t.Fatalf("unrelated box incarnation must stay live")
		}
	})

	t.Run("forgetBox revokes only the named box", func(t *testing.T) {
		client, _, inc1, inc2 := newClientWithIncarnations(t)

		client.forgetBox("box-1")
		if !errors.Is(inc1.Context().Err(), context.Canceled) {
			t.Fatalf("forgetBox must revoke incarnation, got %v", inc1.Context().Err())
		}
		if inc2.Context().Err() != nil {
			t.Fatalf("unrelated box incarnation must stay live")
		}
	})

	t.Run("closeUploadIncarnationsLocked revokes all and closes admissions", func(t *testing.T) {
		client, _, inc1, inc2 := newClientWithIncarnations(t)

		client.mu.Lock()
		client.closeUploadIncarnationsLocked()
		client.mu.Unlock()

		if !errors.Is(inc1.Context().Err(), context.Canceled) || !errors.Is(inc2.Context().Err(), context.Canceled) {
			t.Fatalf("all incarnations must be canceled on close")
		}
		if !client.uploadAdmissionsClosed {
			t.Fatalf("uploadAdmissionsClosed must be set")
		}
		if len(client.uploadIncarnations) != 0 {
			t.Fatalf("all incarnations must be removed, got %d", len(client.uploadIncarnations))
		}
	})
}

func TestUploadIncarnationLockCommitOrdersRevocation(t *testing.T) {
	bx := &sdk.Box{}
	client := &Client{
		homeDir: t.TempDir(),
		boxes:   map[string]*sdk.Box{"box-1": bx},
		uploadBoxFetcher: func(context.Context, string) (*sdk.Box, error) {
			return bx, nil
		},
	}

	_, inc, err := client.PrepareFileUpload(context.Background(), "box-1")
	if err != nil {
		t.Fatal(err)
	}

	unlock := inc.LockCommit()
	revoked := make(chan struct{})
	go func() {
		client.forgetBox("box-1")
		close(revoked)
	}()

	select {
	case <-revoked:
		t.Fatal("revocation completed while commit lock was held")
	case <-inc.Context().Done():
		t.Fatal("incarnation context canceled while commit lock was held")
	case <-time.After(40 * time.Millisecond):
	}

	unlock()

	select {
	case <-revoked:
	case <-time.After(time.Second):
		t.Fatal("revocation did not finish after commit lock released")
	}
	if !errors.Is(inc.Context().Err(), context.Canceled) {
		t.Fatalf("incarnation must be canceled after revocation, got %v", inc.Context().Err())
	}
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
			_, inc, err := client.PrepareFileUpload(context.Background(), "box-1")
			if err == nil && inc.Context().Err() != nil {
				err = errors.New("unexpectedly canceled incarnation")
			}
			done <- err
		}()

		select {
		case err := <-done:
			t.Fatalf("PrepareFileUpload finished while checkpoint lease was held: %v", err)
		case <-time.After(50 * time.Millisecond):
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
		record := `{"version":1,"request":{"operationId":"11111111-1111-4111-8111-111111111111","targetSequence":1,"targetBoxId":"box-1","mode":"recover","archive":{"checkpointId":"22222222-2222-4222-8222-222222222222","exportJobId":"33333333-3333-4333-8333-333333333333","sourceBoxId":"box-0","arcPath":"checkpoints/op-1.boxlite","sizeBytes":128,"sha256":"0000000000000000000000000000000000000000000000000000000000000000","pinnedImage":"alpine@sha256:0000000000000000000000000000000000000000000000000000000000000000"},"platformEnv":{"BOXLITE_BOX_ID":"box-1"}},"stage":"removing"}`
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
	bx := &sdk.Box{}
	var fetches atomic.Int32
	client := &Client{
		homeDir:                t.TempDir(),
		boxes:                  map[string]*sdk.Box{"box-1": bx},
		uploadAdmissionsClosed: true,
		uploadBoxFetcher: func(context.Context, string) (*sdk.Box, error) {
			fetches.Add(1)
			return bx, nil
		},
	}

	_, _, err := client.PrepareFileUpload(context.Background(), "box-1")
	if !sdk.IsStopped(err) {
		t.Fatalf("expected sdk.IsStopped error after admissions closed, got %v", err)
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
			_, _ = io.WriteString(w, `{"boxes":[{"box_id":"native-1","name":"box-1","status":"stopped","image":"alpine:latest","cpus":1,"memory_mib":128,"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}]}`)
		case r.Method == http.MethodGet:
			_, _ = io.WriteString(w, `{"box_id":"native-1","name":"box-1","status":"stopped","image":"alpine:latest","cpus":1,"memory_mib":128,"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}`)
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
	if len(client.uploadIncarnations) != 0 {
		t.Fatalf("expected no uploadIncarnations registered for stopped box, got %d", len(client.uploadIncarnations))
	}
	if len(client.boxes) != 0 {
		t.Fatalf("expected no box handles cached for stopped box, got %d", len(client.boxes))
	}
}

func TestStopAndCheckpointRecoveryRemoveRevokeIncarnation(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		switch {
		case r.Method == http.MethodGet && (r.URL.Path == "/v1/default/boxes" || r.URL.Path == "/v1/boxes"):
			_, _ = io.WriteString(w, `{"boxes":[{"box_id":"native-1","name":"box-1","status":"running","image":"alpine:latest","cpus":1,"memory_mib":128,"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}]}`)
		case r.Method == http.MethodGet:
			_, _ = io.WriteString(w, `{"box_id":"native-1","name":"box-1","status":"running","image":"alpine:latest","cpus":1,"memory_mib":128,"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}`)
		case r.Method == http.MethodPost && filepath.Base(r.URL.Path) == "stop":
			w.WriteHeader(http.StatusOK)
			_, _ = io.WriteString(w, `{"box_id":"native-1","name":"box-1","status":"stopped","image":"alpine:latest","cpus":1,"memory_mib":128,"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}`)
		case r.Method == http.MethodDelete:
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
		runtime: rt,
		homeDir: t.TempDir(),
		logger:  slog.New(slog.NewTextHandler(io.Discard, nil)),
		boxes:   make(map[string]*sdk.Box),
	}
	defer client.Close()

	_, inc, err := client.PrepareFileUpload(context.Background(), "box-1")
	if err != nil {
		t.Fatalf("PrepareFileUpload: %v", err)
	}

	recovery := nativeCheckpointRecovery{client: client, target: "box-1"}
	if err := recovery.Remove(context.Background(), "native-other"); err != nil {
		t.Fatalf("Remove non-matching nativeID: %v", err)
	}
	if inc.Context().Err() != nil {
		t.Fatalf("Remove for non-matching nativeID must not revoke incarnation")
	}

	if err := recovery.Remove(context.Background(), "native-1"); err != nil {
		t.Fatalf("Remove matching nativeID: %v", err)
	}
	if !errors.Is(inc.Context().Err(), context.Canceled) {
		t.Fatalf("Remove for matching nativeID must revoke incarnation, got %v", inc.Context().Err())
	}

	_, incAfterStopPrep, err := client.PrepareFileUpload(context.Background(), "box-1")
	if err != nil {
		t.Fatalf("re-PrepareFileUpload: %v", err)
	}
	if err := client.Stop(context.Background(), "box-1", false); err != nil {
		t.Fatalf("Stop: %v", err)
	}
	if !errors.Is(incAfterStopPrep.Context().Err(), context.Canceled) {
		t.Fatalf("Stop must revoke incarnation, got %v", incAfterStopPrep.Context().Err())
	}

	_, incBeforeClose, err := client.PrepareFileUpload(context.Background(), "box-1")
	if err != nil {
		t.Fatalf("PrepareFileUpload before Close: %v", err)
	}
	if err := client.Close(); err != nil {
		t.Fatalf("Close: %v", err)
	}
	if !errors.Is(incBeforeClose.Context().Err(), context.Canceled) {
		t.Fatalf("Close must revoke incarnation, got %v", incBeforeClose.Context().Err())
	}
	if _, _, err := client.PrepareFileUpload(context.Background(), "box-1"); !sdk.IsStopped(err) {
		t.Fatalf("PrepareFileUpload must reject new admissions after Close with ErrStopped, got %v", err)
	}
}

func TestPrepareFileUploadRevokesStaleLeaseOnStoppedButPreservesPaused(t *testing.T) {
	t.Run("stopped VM revokes stale lease without evicting handle", func(t *testing.T) {
		var status atomic.Value
		status.Store("running")
		server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			w.Header().Set("Content-Type", "application/json")
			curStatus := status.Load().(string)
			switch {
			case r.Method == http.MethodGet && (r.URL.Path == "/v1/default/boxes" || r.URL.Path == "/v1/boxes"):
				_, _ = io.WriteString(w, `{"boxes":[{"box_id":"native-1","name":"box-1","status":"`+curStatus+`","image":"alpine:latest","cpus":1,"memory_mib":128,"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}]}`)
			case r.Method == http.MethodGet:
				_, _ = io.WriteString(w, `{"box_id":"native-1","name":"box-1","status":"`+curStatus+`","image":"alpine:latest","cpus":1,"memory_mib":128,"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}`)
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

		bx, lease, err := client.PrepareFileUpload(context.Background(), "box-1")
		if err != nil {
			t.Fatalf("initial PrepareFileUpload: %v", err)
		}

		status.Store("stopped")
		if _, _, err := client.PrepareFileUpload(context.Background(), "box-1"); !sdk.IsStopped(err) {
			t.Fatalf("PrepareFileUpload on stopped box: got %v, want sdk.IsStopped", err)
		}
		if !errors.Is(lease.Context().Err(), context.Canceled) {
			t.Fatalf("stale lease must be canceled when VM stops, got %v", lease.Context().Err())
		}
		client.mu.RLock()
		cached := client.boxes["box-1"]
		client.mu.RUnlock()
		if cached != bx {
			t.Fatalf("client.boxes[box-1] = %p, want %p (must not evict handle)", cached, bx)
		}
	})

	t.Run("paused VM rejects new admission without revoking existing lease", func(t *testing.T) {
		var status atomic.Value
		status.Store("running")
		server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			w.Header().Set("Content-Type", "application/json")
			curStatus := status.Load().(string)
			switch {
			case r.Method == http.MethodGet && (r.URL.Path == "/v1/default/boxes" || r.URL.Path == "/v1/boxes"):
				_, _ = io.WriteString(w, `{"boxes":[{"box_id":"native-1","name":"box-1","status":"`+curStatus+`","image":"alpine:latest","cpus":1,"memory_mib":128,"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}]}`)
			case r.Method == http.MethodGet:
				_, _ = io.WriteString(w, `{"box_id":"native-1","name":"box-1","status":"`+curStatus+`","image":"alpine:latest","cpus":1,"memory_mib":128,"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}`)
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

		_, lease, err := client.PrepareFileUpload(context.Background(), "box-1")
		if err != nil {
			t.Fatalf("initial PrepareFileUpload: %v", err)
		}

		status.Store("paused")
		if _, _, err := client.PrepareFileUpload(context.Background(), "box-1"); !sdk.IsStopped(err) {
			t.Fatalf("PrepareFileUpload on paused box: got %v, want sdk.IsStopped", err)
		}
		if lease.Context().Err() != nil {
			t.Fatalf("existing lease must remain live when VM is temporarily paused, got %v", lease.Context().Err())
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
			_, _ = io.WriteString(w, `{"box_id":"native-1","name":"box-1","status":"running","image":"alpine:latest","cpus":1,"memory_mib":128,"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}`)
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
