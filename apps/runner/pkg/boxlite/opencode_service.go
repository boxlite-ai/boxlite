// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"context"
	"os"
	"strings"
	"sync"
	"time"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
)

const openCodePort = "47096"

type openCodeBox interface {
	ID() string
	Exec(context.Context, string, ...string) (*boxlite.ExecResult, error)
}

// PrepareOpenCode runs before the SDK creates or looks up a hosted session.
// Runners without the deployment policy retain the SDK's image CLI behavior.
func PrepareOpenCode(ctx context.Context, box *boxlite.Box) error {
	if _, err := os.Lstat(openCodeTarget); os.IsNotExist(err) {
		return nil
	} else if err != nil {
		return err
	}
	return prepareOpenCode(ctx, box)
}

// Only share in-flight work. A later lookup may follow a restart or crash.
type openCodePreparation struct {
	done chan struct{}
	err  error
}

var openCodePreparations sync.Map

func prepareOpenCode(ctx context.Context, box openCodeBox) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	id := box.ID()
	call := &openCodePreparation{done: make(chan struct{})}
	if active, loaded := openCodePreparations.LoadOrStore(id, call); loaded {
		pending := active.(*openCodePreparation)
		select {
		case <-pending.done:
			return pending.err
		case <-ctx.Done():
			return ctx.Err()
		}
	}
	defer openCodePreparations.Delete(id)
	defer close(call.done)
	call.err = ensureOpenCodeService(ctx, box)
	return call.err
}

func ensureOpenCodeService(ctx context.Context, box openCodeBox) error {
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
