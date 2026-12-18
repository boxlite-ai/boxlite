// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"errors"
	"os"
	"path/filepath"
	"testing"

	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/containerd/errdefs"
)

func TestOpenCodeMount(t *testing.T) {
	client := &Client{testAgentRoot: t.TempDir()}
	dir := installOpenCodeFixture(t, client.testAgentRoot)
	m, err := client.planAgentMounts([]dto.VolumeDTO{{MountPath: agentTarget + "-data"}})
	if err != nil || m.source != filepath.Join(client.testAgentRoot, agentTarget) || !m.openCode {
		t.Fatalf("missing direct mount: %v", err)
	}
	for _, path := range []string{"/", "/opt", "/opt/boxlite/tmp/../agents", openCodeTarget, openCodeTarget + "/setup.sh", agentTarget + "/other"} {
		_, err = client.planAgentMounts([]dto.VolumeDTO{{MountPath: path}})
		if !errors.Is(err, errdefs.ErrInvalidArgument) {
			t.Fatalf("overlap %s: got %v", path, err)
		}
	}
	if err := os.Remove(filepath.Join(dir, "opencode-musl")); err != nil {
		t.Fatal(err)
	}
	if _, err := client.planAgentMounts(nil); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("missing runtime: %v", err)
	}
}
