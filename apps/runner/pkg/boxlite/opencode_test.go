// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"errors"
	"path/filepath"
	"testing"

	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/containerd/errdefs"
)

func TestOpenCodeMount(t *testing.T) {
	client := &Client{testAgentRoot: t.TempDir()}
	installOpenCodeFixture(t, client.testAgentRoot)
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
}
