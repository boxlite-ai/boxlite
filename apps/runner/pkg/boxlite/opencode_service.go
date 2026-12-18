// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"context"
	"strings"
	"sync"
	"time"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
)

const openCodePort = "47096"

type serviceGuest interface {
	ID() string
	Exec(context.Context, string, ...string) (*boxlite.ExecResult, error)
}

// PrepareOpenCode runs before the SDK creates or looks up a hosted session.
// Runners without the deployment policy retain the SDK's image CLI behavior.
func PrepareOpenCode(ctx context.Context, box *boxlite.Box) error {
	managed, verified := box.RunnerAgentMount()
	if !managed {
		return nil
	}
	if !verified {
		return &boxlite.Error{Code: boxlite.ErrInvalidState, Message: "managed Agent mount is not verified"}
	}
	return prepareOpenCode(ctx, box)
}

// Only share in-flight work. A later lookup may follow a restart or crash.
type agentPreparation struct {
	done chan struct{}
	err  error
}

var agentPreparations sync.Map

func prepareOpenCode(ctx context.Context, box serviceGuest) error {
	return prepareService(ctx, box, "opencode", ensureOpenCodeService)
}

func prepareService(ctx context.Context, box serviceGuest, name string, ensure func(context.Context, serviceGuest) error) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	id := [2]string{box.ID(), name}
	call := &agentPreparation{done: make(chan struct{})}
	if active, loaded := agentPreparations.LoadOrStore(id, call); loaded {
		pending := active.(*agentPreparation)
		select {
		case <-pending.done:
			return pending.err
		case <-ctx.Done():
			return ctx.Err()
		}
	}
	defer agentPreparations.Delete(id)
	defer close(call.done)
	call.err = ensure(ctx, box)
	return call.err
}

func ensureOpenCodeService(ctx context.Context, box serviceGuest) error {
	setup, cancel := context.WithTimeout(ctx, 30*time.Second)
	result, err := box.Exec(setup, "sh", openCodeTarget+"/setup.sh", openCodePort)
	cancel()
	if err != nil {
		return err
	}
	// Never propagate guest output. Only the SDK reads the service password.
	if result.ExitCode != 0 {
		return openCodeInvalid("OpenCode setup failed. Check the read-only mount, PATH and HOME or XDG_STATE_HOME")
	}
	switch strings.TrimSpace(result.Stdout) {
	case "live":
		return nil
	case "remote":
		return openCodeInvalid("disable OpenCode remote access before creating an agent")
	case "foreign":
		return openCodeInvalid("stop the existing OpenCode service on the other address")
	case "stopped":
		// Start below. The SDK checks the version and authenticates the session.
	default:
		return openCodeInvalid("unexpected OpenCode setup response")
	}

	start, cancel := context.WithTimeout(ctx, 150*time.Second)
	defer cancel()
	result, err = box.Exec(start, "sh", openCodeTarget+"/start.sh")
	if err != nil {
		return err
	}
	lines := strings.Split(strings.TrimSpace(result.Stdout), "\n")
	if result.ExitCode != 0 || lines[len(lines)-1] != "http://0.0.0.0:"+openCodePort {
		return openCodeInvalid("OpenCode failed to start at the expected address")
	}
	return nil
}

func openCodeInvalid(message string) error {
	return &boxlite.Error{Code: boxlite.ErrInvalidState, Message: message}
}
