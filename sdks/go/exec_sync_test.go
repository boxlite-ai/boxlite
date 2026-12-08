package boxlite

import (
	"context"
	"errors"
	"testing"
	"time"
)

func TestExecSyncPreCGOValidation(t *testing.T) {
	t.Run("nil cmd", func(t *testing.T) {
		var cmd *Cmd
		res, err := cmd.Exec(context.Background())
		if res != nil {
			t.Fatalf("got result %+v, want nil", res)
		}
		var e *Error
		if !errors.As(err, &e) || e.Code != ErrInvalidState {
			t.Fatalf("got %v, want ErrInvalidState", err)
		}
		if err := cmd.Run(context.Background()); !errors.As(err, &e) || e.Code != ErrInvalidState {
			t.Fatalf("Run nil cmd: got %v, want ErrInvalidState", err)
		}
	})

	t.Run("nil box on cmd", func(t *testing.T) {
		cmd := &Cmd{Path: "echo", Sync: true}
		res, err := cmd.Exec(context.Background())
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
		cmd := box.Command("echo")
		cmd.Sync = true
		res, err := cmd.Exec(context.Background())
		if res != nil {
			t.Fatalf("got result %+v, want nil", res)
		}
		var e *Error
		if !errors.As(err, &e) || e.Code != ErrInvalidState {
			t.Fatalf("got %v, want ErrInvalidState", err)
		}
	})

	t.Run("max_output_bytes without Sync=true", func(t *testing.T) {
		box := &Box{runtime: &Runtime{closing: make(chan struct{})}}
		cmd := box.Command("echo", "hi")
		cmd.MaxOutputBytes = 4096
		res, err := cmd.Exec(context.Background())
		if res != nil {
			t.Fatalf("got result %+v, want nil", res)
		}
		var e *Error
		if !errors.As(err, &e) || e.Code != ErrInvalidArgument {
			t.Fatalf("Exec: got %v, want ErrInvalidArgument", err)
		}
		if err := cmd.Run(context.Background()); !errors.As(err, &e) || e.Code != ErrInvalidArgument {
			t.Fatalf("Run: got %v, want ErrInvalidArgument", err)
		}
	})

	t.Run("canceled context", func(t *testing.T) {
		ctx, cancel := context.WithCancel(context.Background())
		cancel()
		box := &Box{runtime: &Runtime{closing: make(chan struct{})}}
		cmd := box.Command("echo")
		cmd.Sync = true
		res, err := cmd.Exec(ctx)
		if res != nil {
			t.Fatalf("got result %+v, want nil", res)
		}
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("got %v, want context.Canceled", err)
		}
	})

	invalidCases := []struct {
		name      string
		configure func(*Cmd)
	}{
		{
			name:      "empty command",
			configure: func(c *Cmd) { c.Path = "" },
		},
		{
			name:      "command with NUL",
			configure: func(c *Cmd) { c.Path = "echo\x00hi" },
		},
		{
			name:      "args with NUL",
			configure: func(c *Cmd) { c.Args = []string{"ok", "bad\x00arg"} },
		},
		{
			name:      "env key with NUL",
			configure: func(c *Cmd) { c.Env = map[string]string{"BAD\x00KEY": "val"} },
		},
		{
			name:      "env value with NUL",
			configure: func(c *Cmd) { c.Env = map[string]string{"KEY": "bad\x00val"} },
		},
		{
			name:      "user with NUL",
			configure: func(c *Cmd) { c.User = "root\x00extra" },
		},
		{
			name:      "working dir with NUL",
			configure: func(c *Cmd) { c.Dir = "/tmp\x00extra" },
		},
		{
			name:      "negative timeout",
			configure: func(c *Cmd) { c.Timeout = -1 * time.Millisecond },
		},
		{
			name:      "negative max output bytes",
			configure: func(c *Cmd) { c.MaxOutputBytes = -1 },
		},
	}

	box := &Box{runtime: &Runtime{closing: make(chan struct{})}}
	for _, tc := range invalidCases {
		t.Run(tc.name, func(t *testing.T) {
			cmd := box.Command("echo")
			cmd.Sync = true
			tc.configure(cmd)
			res, err := cmd.Exec(context.Background())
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
