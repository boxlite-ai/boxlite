// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"maps"
	"strings"

	"github.com/boxlite-ai/runner/pkg/api/dto"
)

const openCodeTarget = "/opt/boxlite/agents/opencode"

// The guest resolves its effective user and home at exec time. Never infer
// either from a tag, which may point to a different image after a pull.
func openCodeEnv(box dto.CreateBoxDTO) map[string]string {
	env := make(map[string]string)
	maps.Copy(env, box.Env)
	if path, supplied := env["PATH"]; supplied && !strings.HasPrefix(path+":", openCodeTarget+":") {
		env["PATH"] = openCodeTarget
		if path != "" {
			env["PATH"] += ":" + path
		}
	}
	return env
}
