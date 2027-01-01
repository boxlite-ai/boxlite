// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"encoding/json"
	"fmt"
	"path/filepath"
	"regexp"
	"slices"
)

var legacyAgentPath = regexp.MustCompile("^" + agentTarget + `/\.bundles/[0-9a-f]{64}$`)

// Old hosted exports have no separate Agent marker. The Runner reserved this
// guest path and emitted one read-only local bind with a SHA-256 directory.
func isAgentBundle(volume map[string]json.RawMessage) bool {
	if string(volume["read_only"]) != "true" || string(volume["guest_path"]) != `"`+agentTarget+`"` {
		return false
	}
	for key, value := range volume {
		switch key {
		case "host_path", "guest_path", "read_only":
		case "cloud_volume":
			if string(value) != "false" {
				return false
			}
		default:
			return false
		}
	}
	var host string
	return json.Unmarshal(volume["host_path"], &host) == nil && legacyAgentPath.MatchString(host)
}

// splitAgentLayout returns the positions of a source-host pair of versioned
// tool directories, or -1 for both. Every other volume is left alone.
func (c *Client) splitAgentLayout(volumes []map[string]json.RawMessage) (int, int) {
	var pair [2]migrationBind
	var indices [2]int
	n := 0
	for i, volume := range volumes {
		guest := string(volume["guest_path"])
		if guest != `"`+codexTarget+`"` && guest != `"`+openCodeTarget+`"` {
			continue
		}
		if n == len(pair) || len(volume) != 4 {
			return -1, -1
		}
		raw, err := json.Marshal(volume)
		if err != nil || json.Unmarshal(raw, &pair[n]) != nil {
			return -1, -1
		}
		indices[n] = i
		n++
	}
	root, _ := c.agentRoot()
	if n != len(pair) || !migrationAgentBinds(root, pair[:]) {
		return -1, -1
	}
	return indices[0], indices[1]
}

// A snapshot captured on another host keeps that host's Agent paths. Every
// checkpoint kind rebinds them to this Runner's installation before native
// restore validates mounts.
func (c *Client) rebindAgentBundle(data []byte) ([]byte, error) {
	var manifest, options map[string]json.RawMessage
	if err := json.Unmarshal(data, &manifest); err != nil {
		return nil, err
	}
	if raw := manifest["box_options"]; raw != nil {
		if err := json.Unmarshal(raw, &options); err != nil {
			return nil, err
		}
	}
	updated, err := c.rebindCheckpointVolumes(options, string(manifest["format"]) == `"full"`)
	if err != nil {
		return nil, err
	}
	if !updated {
		return data, nil
	}
	manifest["box_options"], _ = json.Marshal(options)
	return json.Marshal(manifest)
}

func (c *Client) rebindCheckpointVolumes(options map[string]json.RawMessage, full bool) (bool, error) {
	var volumes []map[string]json.RawMessage
	if raw := options["volumes"]; raw != nil {
		if err := json.Unmarshal(raw, &volumes); err != nil {
			return false, err
		}
	}
	bundle := slices.ContainsFunc(volumes, isAgentBundle)
	first, second := c.splitAgentLayout(volumes)
	if !bundle && first < 0 {
		return false, nil
	}
	if !bundle {
		plan, err := c.prepareMigrationAgents()
		if err != nil {
			return false, err
		}
		if full {
			// The saved VM names filesystem exports by volume index (uservolN).
			// Rebind only the roots so later user exports keep their names too.
			root, _ := c.agentRoot()
			for _, i := range []int{first, second} {
				var guest string
				if err := json.Unmarshal(volumes[i]["guest_path"], &guest); err != nil {
					return false, err
				}
				volumes[i]["host_path"], _ = json.Marshal(filepath.Join(root, guest))
			}
		} else {
			host, _ := json.Marshal(plan.source)
			volumes[first] = map[string]json.RawMessage{
				"host_path": host, "guest_path": json.RawMessage(`"` + agentTarget + `"`),
				"read_only": json.RawMessage("true"), "cloud_volume": json.RawMessage("false"),
			}
			volumes = slices.Delete(volumes, second, second+1)
		}
	} else {
		plan, err := c.planAgentMounts(nil)
		if err != nil {
			return false, err
		}
		if plan.source == "" {
			return false, fmt.Errorf("restoring an Agent bundle requires a destination installation")
		}
		for _, volume := range volumes {
			if isAgentBundle(volume) {
				volume["host_path"], _ = json.Marshal(plan.source)
			}
		}
	}
	options["volumes"], _ = json.Marshal(volumes)
	return true, nil
}
