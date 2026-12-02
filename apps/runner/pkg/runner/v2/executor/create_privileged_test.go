package executor

import (
	"context"
	"errors"
	"testing"

	apiclient "github.com/boxlite-ai/boxlite/libs/api-client-go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
)

type createRecordingBackend struct {
	fakeBackend
	created  *dto.CreateBoxDTO
	onCreate func()
	err      error
}

func (b *createRecordingBackend) Create(_ context.Context, options dto.CreateBoxDTO) (string, string, error) {
	b.created = &options
	if b.onCreate != nil {
		b.onCreate()
	}
	return options.Id, "test-runtime", b.err
}

func TestCreateBoxShutdownSuppressesTerminalStatus(t *testing.T) {
	for _, tc := range []struct {
		name string
		err  error
	}{
		{"success", nil},
		{"runtime error", errors.New("runtime shutting down")},
	} {
		t.Run(tc.name, func(t *testing.T) {
			h := newHarness(t, nil)
			b := &createRecordingBackend{onCreate: h.stopReporting, err: tc.err}
			h.executor.backend = b
			job := apiclient.NewJob(testJobId, apiclient.JOBTYPE_CREATE_BOX, apiclient.JOBSTATUS_IN_PROGRESS, "BOX", testBoxId, "2026-01-01T00:00:00Z")
			job.SetPayload(`{"id":"create-box","image":"alpine:3.21"}`)
			h.executor.Execute(t.Context(), job)
			if b.created == nil {
				t.Fatal("CREATE_BOX did not reach the backend")
			}
			h.mu.Lock()
			defer h.mu.Unlock()
			if len(h.reported) != 0 {
				t.Fatalf("retiring runner reported %s", h.reported[0].body.Status)
			}
		})
	}
}

func TestCreateBoxPreservesGuestPrivilege(t *testing.T) {
	for _, tc := range []struct {
		name       string
		payload    string
		privileged bool
	}{
		{"omitted", `{"id":"create-box","image":"alpine:3.21"}`, false},
		{"false", `{"id":"create-box","image":"alpine:3.21","privileged":false}`, false},
		{"true", `{"id":"create-box","image":"alpine:3.21","privileged":true}`, true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			backend := &createRecordingBackend{}
			executor := &Executor{backend: backend}
			if _, err := executor.createBox(context.Background(), &apiclient.Job{Payload: &tc.payload}); err != nil {
				t.Fatal(err)
			}
			if backend.created == nil {
				t.Fatal("CREATE_BOX did not reach the backend")
			}
			if backend.created.Id != "create-box" || backend.created.Privileged != tc.privileged {
				t.Fatalf("backend received id=%q privileged=%t, want id=create-box privileged=%t", backend.created.Id, backend.created.Privileged, tc.privileged)
			}
		})
	}
}
