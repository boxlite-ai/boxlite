// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"os"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
)

type agentMounts struct {
	root     string
	openCode sdk.BoxOption
	codex    string
}

func (c *Client) planAgentMounts(volumes []dto.VolumeDTO) (agentMounts, error) {
	root, owner := "/", uint32(0)
	if c.testAgentRoot != "" {
		root, owner = c.testAgentRoot, uint32(os.Getuid())
	}
	openCode, err := openCodeMount(root, owner, volumes)
	if err != nil {
		return agentMounts{}, err
	}
	codex, err := codexMount(root, owner, volumes)
	if err != nil {
		return agentMounts{}, err
	}
	return agentMounts{root: root, openCode: openCode, codex: codex}, nil
}
