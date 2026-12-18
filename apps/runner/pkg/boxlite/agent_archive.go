// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"bytes"
	"encoding/json"
	"fmt"
	"regexp"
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

func (c *Client) rebindAgentBundle(data []byte) ([]byte, error) {
	if !bytes.Contains(data, []byte(".bundles/")) {
		return data, nil
	}
	var manifest, options map[string]json.RawMessage
	if err := json.Unmarshal(data, &manifest); err != nil {
		return nil, err
	}
	if raw := manifest["box_options"]; raw != nil {
		if err := json.Unmarshal(raw, &options); err != nil {
			return nil, err
		}
	}
	var volumes []map[string]json.RawMessage
	if raw := options["volumes"]; raw != nil {
		if err := json.Unmarshal(raw, &volumes); err != nil {
			return nil, err
		}
	}
	for _, volume := range volumes {
		if !isAgentBundle(volume) {
			continue
		}
		plan, err := c.planAgentMounts(nil)
		if err != nil {
			return nil, err
		}
		if plan.source == "" {
			return nil, fmt.Errorf("restoring an Agent bundle requires a destination installation")
		}
		volume["host_path"], _ = json.Marshal(plan.source)
		options["volumes"], _ = json.Marshal(volumes)
		manifest["box_options"], _ = json.Marshal(options)
		return json.Marshal(manifest)
	}
	return data, nil
}
