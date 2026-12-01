package controllers

import (
	"context"
	"errors"
	"io"
	"testing"
	"time"
)

func TestFileUploadSlotsApplyBackpressureAndCancelWorker(t *testing.T) {
	drain := make(chan struct{})
	copyStopped := make(chan error, 1)
	session := newFileUploadSession(t.Context(), uploadOwner{}, func(ctx context.Context, body io.Reader) error {
		select {
		case <-drain:
		case <-ctx.Done():
		}
		_, err := io.Copy(io.Discard, body)
		copyStopped <- err
		return err
	})
	for offset := range fileUploadSlots {
		if err := session.beginAppend(t.Context(), uint64(offset)); err != nil {
			t.Fatal(err)
		}
		if _, err := session.finishAppend(t.Context(), []byte{1}); err != nil {
			t.Fatal(err)
		}
	}

	ctx, cancel := context.WithTimeout(t.Context(), 25*time.Millisecond)
	defer cancel()
	if err := session.beginAppend(ctx, fileUploadSlots); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("fifth chunk admission: %v, want a timeout while the worker is stalled", err)
	}
	if err := session.abort(); err != nil {
		t.Fatal(err)
	}
	select {
	case err := <-copyStopped:
		if !errors.Is(err, errUploadCancelled) {
			t.Fatalf("worker stopped with %v, want cancellation", err)
		}
	case <-time.After(time.Second):
		t.Fatal("worker did not wake when the upload was cancelled")
	}
}

func TestFileUploadSessionShutdownFailsCompletion(t *testing.T) {
	parent, shutdown := context.WithCancel(t.Context())
	defer shutdown()
	extractionDrained := make(chan struct{})
	releaseExtractor := make(chan struct{})
	defer close(releaseExtractor)
	session := newFileUploadSession(parent, uploadOwner{}, func(_ context.Context, body io.Reader) error {
		if _, err := io.Copy(io.Discard, body); err != nil {
			return err
		}
		close(extractionDrained)
		<-releaseExtractor
		return nil
	})
	if err := session.beginAppend(t.Context(), 0); err != nil {
		t.Fatal(err)
	}
	if _, err := session.finishAppend(t.Context(), []byte("data")); err != nil {
		t.Fatal(err)
	}
	result := make(chan error, 1)
	go func() { result <- session.complete(t.Context(), 4) }()
	select {
	case <-extractionDrained:
	case <-time.After(time.Second):
		t.Fatal("extraction did not reach EOF")
	}
	shutdown()
	select {
	case err := <-result:
		if err == nil {
			t.Fatal("completion reported success without the extractor's result")
		}
	case <-time.After(time.Second):
		t.Fatal("completion did not wake on shutdown")
	}
}
