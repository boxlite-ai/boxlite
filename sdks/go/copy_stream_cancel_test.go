package boxlite

import (
	"context"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"sync/atomic"
	"testing"
	"time"
)

func TestCopyInStreamCancellationUnblocksWrite(t *testing.T) {
	started := make(chan struct{})
	release := make(chan struct{})
	box := copyInTestBox(t, func(w http.ResponseWriter, _ *http.Request) {
		close(started)
		<-release
		w.WriteHeader(http.StatusInternalServerError)
	})
	defer close(release)
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	copied := make(chan error, 1)
	go func() { copied <- box.CopyInStream(ctx, "/dst", continuousUploadReader{}) }()
	select {
	case <-started:
	case err := <-copied:
		t.Fatalf("copy failed before reaching the blocked upload: %v", err)
	case <-time.After(3 * time.Second):
		t.Fatal("copy did not reach the upload endpoint")
	}
	cancel()
	select {
	case err := <-copied:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("copy returned %v, want context cancellation", err)
		}
	case <-time.After(time.Second):
		t.Fatal("copy remained blocked while the receiving side withheld reads")
	}
}

func TestCopyInStreamNotifiesBlockedReaderOfNativeFailure(t *testing.T) {
	box := copyInTestBox(t, func(w http.ResponseWriter, r *http.Request) {
		if err := http.NewResponseController(w).EnableFullDuplex(); err != nil {
			t.Error(err)
			return
		}
		var first [1]byte
		if _, err := io.ReadFull(r.Body, first[:]); err != nil || first[0] != 'x' {
			t.Errorf("initial upload byte: %q, %v", first, err)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		w.Header().Set("Connection", "close")
		w.WriteHeader(http.StatusConflict)
		_, _ = io.WriteString(w, `{"error":{"message":"guest refused the copy","type":"InvalidStateError","code":"invalid_state"}}`)
	})
	reader := &uploadAwaitingFailure{first: true, failure: make(chan error, 1), cancelled: t.Context().Done()}
	result := make(chan error, 1)
	go func() { result <- box.CopyInStream(t.Context(), "/dst", reader) }()
	select {
	case err := <-result:
		var failure *Error
		if !errors.As(err, &failure) || failure.Code != ErrInvalidState {
			t.Fatalf("native failure did not reach the blocked reader: %v", err)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("reader remained blocked after native copy failed")
	}
}

func copyInTestBox(t *testing.T, upload http.HandlerFunc) *Box {
	box, _ := copyInTestBoxAndRuntime(t, upload)
	return box
}

func copyInTestBoxAndRuntime(t *testing.T, upload http.HandlerFunc) (*Box, *Runtime) {
	t.Helper()
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.Method == http.MethodGet && r.URL.Path == "/v1/config":
			w.Header().Set("Content-Type", "application/json")
			_, _ = io.WriteString(w, `{"capabilities":{"file_upload_chunks_enabled":false}}`)
		case r.Method == http.MethodGet && r.URL.Path == "/v1/boxes/box1":
			_, _ = io.WriteString(w, `{"box_id":"box1","status":"running","created_at":"2026-07-14T00:00:00Z","updated_at":"2026-07-14T00:00:00Z","image":"alpine","cpus":1,"memory_mib":256}`)
		case r.Method == http.MethodPut && r.URL.Path == "/v1/boxes/box1/files":
			upload(w, r)
		default:
			t.Errorf("unexpected HTTP request: %s %s", r.Method, r.URL.Path)
			http.NotFound(w, r)
		}
	}))
	t.Cleanup(server.Close)
	runtime, err := NewRest(BoxliteRestOptions{URL: server.URL})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { runtime.Close() })
	box, err := runtime.Get(t.Context(), "box1")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = box.Close() })
	return box, runtime
}

func TestCopyInStreamRuntimeCloseUnblocksObserverReader(t *testing.T) {
	started := make(chan struct{})
	release := make(chan struct{})
	box, runtime := copyInTestBoxAndRuntime(t, func(w http.ResponseWriter, _ *http.Request) {
		close(started)
		<-release
		w.WriteHeader(http.StatusInternalServerError)
	})
	defer close(release)
	reader := &uploadAwaitingFailure{first: true, failure: make(chan error, 1), cancelled: t.Context().Done()}
	result := make(chan error, 1)
	go func() { result <- box.CopyInStream(t.Context(), "/dst", reader) }()
	select {
	case <-started:
	case err := <-result:
		t.Fatalf("copy failed before reaching the upload endpoint: %v", err)
	case <-time.After(3 * time.Second):
		t.Fatal("copy did not reach the upload endpoint")
	}
	runtime.Close()
	select {
	case err := <-result:
		if !errors.Is(err, ErrRuntimeClosed) {
			t.Fatalf("copy returned %v, want ErrRuntimeClosed", err)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("reader remained blocked after runtime.Close()")
	}
}

func TestCopyInStreamRuntimeCloseUnblocksWrite(t *testing.T) {
	started := make(chan struct{})
	release := make(chan struct{})
	box, runtime := copyInTestBoxAndRuntime(t, func(w http.ResponseWriter, _ *http.Request) {
		close(started)
		<-release
		w.WriteHeader(http.StatusInternalServerError)
	})
	defer close(release)
	copied := make(chan error, 1)
	go func() { copied <- box.CopyInStream(t.Context(), "/dst", continuousUploadReader{}) }()
	select {
	case <-started:
	case err := <-copied:
		t.Fatalf("copy failed before reaching the blocked upload: %v", err)
	case <-time.After(3 * time.Second):
		t.Fatal("copy did not reach the upload endpoint")
	}
	runtime.Close()
	select {
	case err := <-copied:
		if !errors.Is(err, ErrRuntimeClosed) {
			t.Fatalf("copy returned %v, want ErrRuntimeClosed", err)
		}
	case <-time.After(time.Second):
		t.Fatal("copy remained blocked while the receiving side withheld reads")
	}
}

func TestCopyInStreamDoesNotReportFailureAfterReadError(t *testing.T) {
	box := copyInTestBox(t, func(w http.ResponseWriter, r *http.Request) {
		// Wait for client abort to close the upload stream, then return an error.
		_, _ = io.ReadAll(r.Body)
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusConflict)
		_, _ = io.WriteString(w, `{"error":{"message":"late native failure","type":"InvalidStateError","code":"invalid_state"}}`)
	})
	readErr := errors.New("source read failed")
	reader := &failAfterFirstByteReader{first: true, err: readErr}
	err := box.CopyInStream(t.Context(), "/dst", reader)
	if !errors.Is(err, readErr) {
		t.Fatalf("copy returned %v, want %v", err, readErr)
	}
	if reader.reported.Load() {
		t.Fatal("ReportCopyInFailure was called after Read failed")
	}
}

type failAfterFirstByteReader struct {
	first    bool
	err      error
	reported atomic.Bool
}

func (r *failAfterFirstByteReader) Read(buffer []byte) (int, error) {
	if r.first {
		r.first = false
		buffer[0] = 'x'
		return 1, nil
	}
	return 0, r.err
}

func (r *failAfterFirstByteReader) ReportCopyInFailure(error) {
	r.reported.Store(true)
}

type uploadAwaitingFailure struct {
	first     bool
	failure   chan error
	cancelled <-chan struct{}
}

func (r *uploadAwaitingFailure) Read(buffer []byte) (int, error) {
	if r.first {
		r.first = false
		buffer[0] = 'x'
		return 1, nil
	}
	select {
	case err := <-r.failure:
		return 0, err
	case <-r.cancelled:
		return 0, context.Canceled
	}
}

func (r *uploadAwaitingFailure) ReportCopyInFailure(err error) { r.failure <- err }

type continuousUploadReader struct{}

func (continuousUploadReader) Read(buffer []byte) (int, error) {
	clear(buffer)
	return len(buffer), nil
}
