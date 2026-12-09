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
	"sync/atomic"
	"testing"
	"time"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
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
		uploadGuestChecker: func(context.Context, *sdk.Box) error {
			return nil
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

func TestPrepareFileUploadRejectsGuestErrorBoxChangeAndShutdown(t *testing.T) {
	t.Run("guest probe failure does not register incarnation", func(t *testing.T) {
		bx := &sdk.Box{}
		wantErr := &sdk.Error{Code: sdk.ErrUnsupported, Message: "guest too old"}
		client := &Client{
			homeDir: t.TempDir(),
			boxes:   map[string]*sdk.Box{"box-1": bx},
			uploadBoxFetcher: func(context.Context, string) (*sdk.Box, error) {
				return bx, nil
			},
			uploadGuestChecker: func(context.Context, *sdk.Box) error {
				return wantErr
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

	t.Run("box replaced during guest probe returns stopped", func(t *testing.T) {
		bx := &sdk.Box{}
		replacement := &sdk.Box{}
		var client *Client
		client = &Client{
			homeDir: t.TempDir(),
			boxes:   map[string]*sdk.Box{"box-1": bx},
			uploadBoxFetcher: func(context.Context, string) (*sdk.Box, error) {
				return bx, nil
			},
			uploadGuestChecker: func(context.Context, *sdk.Box) error {
				client.mu.Lock()
				client.boxes["box-1"] = replacement
				client.mu.Unlock()
				return nil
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
			uploadGuestChecker: func(context.Context, *sdk.Box) error {
				return nil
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
			uploadGuestChecker: func(context.Context, *sdk.Box) error { return nil },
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
		uploadGuestChecker: func(context.Context, *sdk.Box) error {
			return nil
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
			uploadGuestChecker: func(context.Context, *sdk.Box) error {
				return nil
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
			uploadGuestChecker: func(context.Context, *sdk.Box) error {
				return nil
			},
		}

		opsRoot := client.checkpointOperations().Root
		if err := os.MkdirAll(opsRoot, 0700); err != nil {
			t.Fatal(err)
		}
		sum := sha256.Sum256([]byte("box-1"))
		recordPath := filepath.Join(opsRoot, hex.EncodeToString(sum[:])+".json")
		record := `{"request":{"operationId":"op-1","sequence":1,"target":"box-1"},"stage":"publishing"}`
		if err := os.WriteFile(recordPath, []byte(record), 0600); err != nil {
			t.Fatal(err)
		}

		if _, _, err := client.PrepareFileUpload(context.Background(), "box-1"); err == nil {
			t.Fatal("expected error for unfinished checkpoint operation")
		}
		if fetches.Load() != 0 {
			t.Fatalf("PrepareFileUpload must not fetch box when checkpoint operation is not idle")
		}
	})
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
		uploadGuestChecker: func(context.Context, *sdk.Box) error {
			return nil
		},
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
	if _, _, err := client.PrepareFileUpload(context.Background(), "box-1"); err == nil {
		t.Fatal("PrepareFileUpload must reject new admissions after Close")
	}
}
