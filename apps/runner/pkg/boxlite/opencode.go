// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"fmt"
	"maps"
	"os"
	"strings"
	"syscall"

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

func checkAgentPath(path string, owner uint32, kind os.FileMode) error {
	info, err := os.Lstat(path)
	if err != nil {
		return fmt.Errorf("check agent installation: %w", err)
	}
	stat, ok := info.Sys().(*syscall.Stat_t)
	if !ok || stat.Uid != owner || info.Mode().Type() != kind || (kind != os.ModeSymlink && info.Mode()&0o022 != 0) {
		return fmt.Errorf("unsafe agent installation at %s", path)
	}
	return nil
}
