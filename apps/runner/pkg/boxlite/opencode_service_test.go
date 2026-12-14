// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"context"
	"errors"
	"slices"
	"strings"
	"testing"
	"testing/synctest"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
)

type serviceBox struct {
	id   string
	exec func(context.Context, string, ...string) (*boxlite.ExecResult, error)
}

func (b serviceBox) ID() string { return b.id }

func (b serviceBox) Exec(ctx context.Context, cmd string, args ...string) (*boxlite.ExecResult, error) {
	return b.exec(ctx, cmd, args...)
}

func TestOpenCodeEnv(t *testing.T) {
	for _, image := range []string{"base:v0.1.0", "node@sha256:abc", "python:latest"} {
		box := dto.CreateBoxDTO{Image: "ghcr.io/boxlite-ai/boxlite-agent-" + image}
		env := openCodeEnv(box)
		if env["HOME"] != "/home/boxlite" || !strings.HasPrefix(env["PATH"], openCodeTarget+":") {
			t.Fatalf("missing service environment for %s", image)
		}
		box.RunAsUser = "other"
		if _, ok := openCodeEnv(box)["HOME"]; ok {
			t.Fatal("overrode a custom user's home")
		}
	}
	box := dto.CreateBoxDTO{Image: "custom/app"}
	if len(openCodeEnv(box)) != 0 {
		t.Fatal("overrode custom image defaults")
	}
	box.Env = map[string]string{"HOME": "/mine", "PATH": "/tools:/bin", "XDG_STATE_HOME": "/state"}
	env := openCodeEnv(box)
	if env["PATH"] != openCodeTarget+":/tools:/bin" || env["HOME"] != "/mine" || env["XDG_STATE_HOME"] != "/state" || box.Env["PATH"] != "/tools:/bin" {
		t.Fatal("lost explicit settings or mutated the request")
	}
}

func TestOpenCodeService(t *testing.T) {
	for _, tc := range []struct {
		state, reply string
		exit         int
		ok           bool
	}{
		{"live", "", 0, true},
		{"stopped", "starting\nhttp://0.0.0.0:47096\n", 0, true},
		{"stopped", "http://0.0.0.0:47097", 0, false},
		{"stopped", "private", 1, false},
		{"live", "", 78, false},
		{"foreign", "", 0, false},
		{"remote", "", 0, false},
		{"private", "", 0, false},
	} {
		calls := 0
		box := serviceBox{id: t.Name(), exec: func(ctx context.Context, cmd string, args ...string) (*boxlite.ExecResult, error) {
			calls++
			_, bounded := ctx.Deadline()
			if cmd != "sh" || !bounded {
				t.Fatal("expected a bounded shell execution")
			}
			if calls == 1 && slices.Equal(args, []string{openCodeTarget + "/setup.sh", "47096"}) {
				if tc.state == "stopped" {
					return &boxlite.ExecResult{Stdout: "stopped\n"}, nil
				}
				return &boxlite.ExecResult{Stdout: tc.state, ExitCode: tc.exit}, nil
			}
			if calls != 2 || !slices.Equal(args, []string{openCodeTarget + "/start.sh"}) {
				t.Fatalf("unexpected invocation %v", args)
			}
			return &boxlite.ExecResult{Stdout: tc.reply, ExitCode: tc.exit}, nil
		}}
		err := prepareOpenCode(t.Context(), box)
		if (err == nil) != tc.ok || (err != nil && (!boxlite.IsInvalidState(err) || strings.Contains(err.Error(), "private"))) || (calls == 2) != (tc.state == "stopped") {
			t.Fatalf("%+v: calls=%d error=%v", tc, calls, err)
		}
	}
}

func TestOpenCodeConcurrentPreparationAndRecovery(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		release := make(chan struct{})
		calls := 0
		box := serviceBox{id: t.Name(), exec: func(ctx context.Context, cmd string, args ...string) (*boxlite.ExecResult, error) {
			calls++
			if calls == 1 {
				<-release
				return &boxlite.ExecResult{Stdout: "stopped"}, nil
			}
			if calls == 2 {
				return &boxlite.ExecResult{Stdout: "http://0.0.0.0:47096"}, nil
			}
			return nil, context.DeadlineExceeded
		}}
		results := make(chan error, 3)
		for range 2 {
			go func() { results <- prepareOpenCode(t.Context(), box) }()
		}
		synctest.Wait()
		ctx, cancel := context.WithCancel(t.Context())
		go func() { results <- prepareOpenCode(ctx, box) }()
		synctest.Wait()
		cancel()
		if !errors.Is(<-results, context.Canceled) {
			t.Fatal("waiting request ignored cancellation")
		}
		close(release)
		for range 2 {
			if err := <-results; err != nil {
				t.Fatal(err)
			}
		}
		if calls != 2 || !errors.Is(prepareOpenCode(t.Context(), box), context.DeadlineExceeded) {
			t.Fatal("expected one startup and a new check on later access")
		}
	})
}
