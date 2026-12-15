// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"context"
	"crypto/sha256"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"time"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/containerd/errdefs"
	"github.com/google/uuid"
)

const codexTarget = "/opt/boxlite/agents/codex"
const codexRelease = "0.177.4/linux-amd64"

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

func codexMount(root string, owner uint32, volumes []dto.VolumeDTO) (boxlite.BoxOption, error) {
	for _, volume := range volumes {
		target := filepath.Join("/", volume.MountPath)
		if target == "/" || strings.HasPrefix(target+"/", codexTarget+"/") || strings.HasPrefix(codexTarget+"/", target+"/") {
			return nil, errdefs.ErrInvalidArgument.WithMessage("volume overlaps reserved Codex path " + codexTarget)
		}
	}
	dir := filepath.Join(root, codexTarget)
	release := filepath.Join(dir, codexRelease)
	// A missing or incomplete deployment must not prevent ordinary Box use.
	if !codexReady(root, owner, release) {
		return nil, nil
	}
	current := filepath.Join(dir, "current")
	if checkAgentPath(current, owner, os.ModeSymlink) != nil {
		return nil, nil
	}
	if target, err := os.Readlink(current); err != nil || target != release {
		return nil, nil
	}
	// Keep existing Boxes on their immutable release across policy changes.
	return boxlite.WithBindMountReadOnly(release, codexTarget), nil
}

func codexReady(root string, owner uint32, release string) bool {
	for path := release; path != root; path = filepath.Dir(path) {
		if path == filepath.Dir(path) || checkAgentPath(path, owner, os.ModeDir) != nil {
			return false
		}
	}
	for _, name := range []string{"codex", "LICENSE", "NOTICE", "common.sh", "setup.sh", "start.sh"} {
		if checkAgentPath(filepath.Join(release, name), owner, 0) != nil {
			return false
		}
	}
	info, err := os.Stat(filepath.Join(release, "codex"))
	return err == nil && info.Mode()&0o111 != 0
}

// A path in the guest cannot prove that this Box got the Runner bind.
// Keep the receipt outside the exported release, indexed by native Box ID.
// Only the creator writes it. Adoption must not bless an older unbound Box.
func codexReceipt(root, id string) string {
	return filepath.Join(root, codexTarget, ".boxes", fmt.Sprintf("%x", sha256.Sum256([]byte(id))))
}

func recordCodexMount(root, id string) error {
	path := codexReceipt(root, id)
	if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
		return err
	}
	return os.WriteFile(path, []byte(codexRelease), 0o600)
}

func PrepareCodex(ctx context.Context, box *boxlite.Box) error {
	return prepareCodex(ctx, box, "/", 0)
}

func prepareCodex(ctx context.Context, box serviceGuest, root string, owner uint32) error {
	receipt := codexReceipt(root, box.ID())
	release := filepath.Join(root, codexTarget, codexRelease)
	if !codexReady(root, owner, release) || checkAgentPath(filepath.Dir(receipt), owner, os.ModeDir) != nil ||
		checkAgentPath(receipt, owner, 0) != nil {
		return codexUnavailable()
	}
	if data, err := os.ReadFile(receipt); err != nil || string(data) != codexRelease {
		return codexUnavailable()
	}
	return prepareService(ctx, box, "codex", ensureCodexService)
}

func codexUnavailable() error {
	return &boxlite.Error{Code: boxlite.ErrInvalidState, Message: "managed Codex " + codexRelease + " unavailable in this Box. Verify Runner provisioning and recreate the Box"}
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
		return &boxlite.Error{Code: boxlite.ErrInvalidState, Message: "Codex " + codexRelease + " " + stage + " failed. Check the read-only mount, sh, writable HOME and service port 47098"}
	}
	return codexUnavailable()
}
