package boxlite

import (
	"context"
	"errors"
	"testing"
	"time"
)

func TestExecSyncPreCGOValidation(t *testing.T) {
	t.Run("nil box", func(t *testing.T) {
		var box *Box
		res, err := box.ExecSync(context.Background(), "echo", nil, nil)
		if res != nil {
			t.Fatalf("got result %+v, want nil", res)
		}
		var e *Error
		if !errors.As(err, &e) || e.Code != ErrInvalidState {
			t.Fatalf("got %v, want ErrInvalidState", err)
		}
	})

	t.Run("zero value box", func(t *testing.T) {
		box := &Box{}
		res, err := box.ExecSync(context.Background(), "echo", nil, nil)
		if res != nil {
			t.Fatalf("got result %+v, want nil", res)
		}
		var e *Error
		if !errors.As(err, &e) || e.Code != ErrInvalidState {
			t.Fatalf("got %v, want ErrInvalidState", err)
		}
	})

	t.Run("canceled context", func(t *testing.T) {
		ctx, cancel := context.WithCancel(context.Background())
		cancel()
		box := &Box{runtime: &Runtime{closing: make(chan struct{})}}
		res, err := box.ExecSync(ctx, "echo", nil, nil)
		if res != nil {
			t.Fatalf("got result %+v, want nil", res)
		}
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("got %v, want context.Canceled", err)
		}
	})

	invalidCases := []struct {
		name    string
		command string
		args    []string
		opts    *SyncExecOptions
	}{
		{
			name:    "empty command",
			command: "",
		},
		{
			name:    "command with NUL",
			command: "echo\x00hi",
		},
		{
			name:    "args with NUL",
			command: "echo",
			args:    []string{"ok", "bad\x00arg"},
		},
		{
			name:    "env key with NUL",
			command: "echo",
			opts:    &SyncExecOptions{Env: map[string]string{"BAD\x00KEY": "val"}},
		},
		{
			name:    "env value with NUL",
			command: "echo",
			opts:    &SyncExecOptions{Env: map[string]string{"KEY": "bad\x00val"}},
		},
		{
			name:    "user with NUL",
			command: "echo",
			opts:    &SyncExecOptions{User: "root\x00extra"},
		},
		{
			name:    "working dir with NUL",
			command: "echo",
			opts:    &SyncExecOptions{WorkingDir: "/tmp\x00extra"},
		},
		{
			name:    "negative timeout",
			command: "echo",
			opts:    &SyncExecOptions{Timeout: -1 * time.Millisecond},
		},
		{
			name:    "negative max output bytes",
			command: "echo",
			opts:    &SyncExecOptions{MaxOutputBytes: -1},
		},
	}

	box := &Box{runtime: &Runtime{closing: make(chan struct{})}}
	for _, tc := range invalidCases {
		t.Run(tc.name, func(t *testing.T) {
			res, err := box.ExecSync(context.Background(), tc.command, tc.args, tc.opts)
			if res != nil {
				t.Fatalf("got result %+v, want nil", res)
			}
			var e *Error
			if !errors.As(err, &e) || e.Code != ErrInvalidArgument {
				t.Fatalf("got %v, want ErrInvalidArgument", err)
			}
		})
	}
}
