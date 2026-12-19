// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"encoding/json"
	"fmt"
	"os"
	"slices"
	"strings"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"golang.org/x/sys/unix"
)

// Check the first member only. Native import remains responsible for the disk checksums.
func ValidateDiskPolicy(path string, expected *dto.OutboundNetworkPolicy) error {
	file, err := os.OpenFile(path, os.O_RDONLY|unix.O_NOFOLLOW|unix.O_NONBLOCK, 0)
	if err != nil {
		return err
	}
	defer file.Close()
	info, err := file.Stat()
	if err != nil || !info.Mode().IsRegular() {
		return fmt.Errorf("expected a regular disk archive")
	}
	input, closeArchive, err := checkpointArchiveReader(file)
	if err != nil {
		return err
	}
	defer closeArchive()
	_, manifest, err := readCheckpointManifest(input)
	if err != nil {
		return err
	}
	return checkDiskPolicy(manifest, expected)
}

func checkDiskPolicy(data []byte, expected *dto.OutboundNetworkPolicy) error {
	var m struct {
		Format  string          `json:"format"`
		Version uint32          `json:"version"`
		Tagged  uint32          `json:"format_version"`
		Memory  json.RawMessage `json:"memory_checkpoint"`
		Options struct {
			Network json.RawMessage `json:"network"`
			Deny    json.RawMessage `json:"deny_net"`
		} `json:"box_options"`
	}
	if err := json.Unmarshal(data, &m); err != nil {
		return err
	}
	if m.Memory != nil && string(m.Memory) != "null" {
		return fmt.Errorf("expected disk archive")
	}
	tagged := m.Format == "disk" && m.Tagged == 8 && m.Version == 0
	if !tagged && (m.Version < 1 || m.Version > 7 || m.Format != "" || m.Tagged != 0) {
		return fmt.Errorf("unsupported disk format")
	}
	if expected == nil {
		if tagged || m.Options.Deny != nil {
			return fmt.Errorf("extended archive requires an outbound policy")
		}
		return nil
	}
	if expected.Validate() != nil || !expected.Complete() {
		return fmt.Errorf("incomplete outbound policy")
	}
	extended := !expected.Unmarked && (len(expected.DenyNet) > 0 || slices.ContainsFunc(expected.AllowNet, func(rule string) bool { return strings.Contains(rule, ":") }))
	if tagged != extended || tagged != (m.Options.Deny != nil) {
		return fmt.Errorf("outbound disk encoding mismatch")
	}
	var deny []string
	if tagged && (json.Unmarshal(m.Options.Deny, &deny) != nil || deny == nil) {
		return fmt.Errorf("invalid disk exclusions")
	}
	network := sdk.OutboundNetworkInfo{Mode: sdk.NetworkModeDisabled, DenyNet: deny}
	if string(m.Options.Network) != `"Disabled"` {
		var value struct {
			Enabled *struct {
				Allows []string `json:"allow_net"`
			}
		}
		if json.Unmarshal(m.Options.Network, &value) != nil || value.Enabled == nil || value.Enabled.Allows == nil {
			return fmt.Errorf("incomplete disk network")
		}
		network.Mode = sdk.NetworkModeEnabled
		network.AllowNet = value.Enabled.Allows
	}
	if !expected.Matches(&sdk.NetworkInfo{Outbound: network}) {
		return fmt.Errorf("disk outbound policy mismatch")
	}
	return nil
}
