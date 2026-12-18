// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"context"
	"fmt"
	"strings"
	"time"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/google/uuid"
)

const codexTarget = "/opt/boxlite/agents/codex"

// Only a canonical native UUID routes to Codex. The SDK still looks up the
// thread inside the authorized Box. OpenCode retains its own ID validation.
func IsCodexAgent(id string) bool {
	suffix, ok := strings.CutPrefix(id, "codex_")
	if !ok || len(suffix) != 36 {
		return false
	}
	native, err := uuid.Parse(suffix)
	return err == nil && native.String() == suffix
}

type managedGuest interface {
	serviceGuest
	RunnerAgentMount() (managed, verified bool)
}

func PrepareCodex(ctx context.Context, box *boxlite.Box) error {
	return prepareCodex(ctx, box)
}

func prepareCodex(ctx context.Context, box managedGuest) error {
	if managed, verified := box.RunnerAgentMount(); !managed || !verified {
		return codexUnavailable()
	}
	return prepareService(ctx, box, "codex", ensureCodexService)
}

func codexUnavailable() error {
	return &boxlite.Error{Code: boxlite.ErrInvalidState, Message: "managed Codex requires a verified read-only Agent mount on this boot"}
}

func ensureCodexService(ctx context.Context, box serviceGuest) error {
	for _, stage := range []string{"setup", "start"} {
		step, cancel := context.WithTimeout(ctx, 30*time.Second)
		result, err := box.Exec(step, "sh", codexTarget+"/"+stage+".sh")
		cancel()
		if err != nil {
			return fmt.Errorf("Codex %s: %w", stage, err)
		}
		if result.ExitCode == 0 {
			switch strings.TrimSpace(result.Stdout) {
			case "live":
				return nil
			case "stopped":
				if stage == "setup" {
					continue
				}
			}
		}
		// Guest stdout and stderr can contain credentials.
		return &boxlite.Error{Code: boxlite.ErrInvalidState, Message: "Codex " + stage + " failed. Check the read-only mount, sh, writable HOME and service port 47098"}
	}
	return codexUnavailable()
}
