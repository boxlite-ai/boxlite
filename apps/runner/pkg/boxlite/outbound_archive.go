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

type archivePolicy struct {
	Format  string          `json:"format"`
	Version json.RawMessage `json:"version"`
	Tagged  json.RawMessage `json:"format_version"`
	Memory  json.RawMessage `json:"memory_checkpoint"`
	Options struct {
		Network json.RawMessage `json:"network"`
		Deny    json.RawMessage `json:"deny_net"`
	} `json:"box_options"`
}

func checkDiskPolicy(data []byte, expected *dto.OutboundNetworkPolicy) error {
	var m archivePolicy
	if err := json.Unmarshal(data, &m); err != nil {
		return err
	}
	var version uint32
	tagged := m.Format == "disk" && string(m.Tagged) == "8" && m.Version == nil
	if !tagged && (m.Format != "" || m.Tagged != nil || json.Unmarshal(m.Version, &version) != nil || version < 1 || version > 7) {
		return fmt.Errorf("unsupported disk format")
	}
	if m.Memory != nil && (tagged || string(m.Memory) != "null") {
		return fmt.Errorf("expected disk archive")
	}
	if expected == nil {
		if tagged || m.Options.Deny != nil {
			return fmt.Errorf("extended archive requires an outbound policy")
		}
		return nil
	}
	if expected.Validate() != nil || expected.AllowNet == nil || (!expected.Unmarked && !expected.Complete()) {
		return fmt.Errorf("incomplete outbound policy")
	}
	extended := !expected.Unmarked && (len(expected.DenyNet) > 0 || slices.ContainsFunc(expected.AllowNet, func(rule string) bool { return strings.Contains(rule, ":") }))
	if tagged != extended || tagged != (m.Options.Deny != nil) {
		return fmt.Errorf("outbound disk encoding mismatch")
	}
	return m.compare(expected, false)
}

// A memory snapshot preserves the original NIC. A runtime block takes
// precedence over its saved allow list when deriving the effective policy.
func checkImportPolicy(data []byte, full bool, expected *dto.OutboundNetworkPolicy) error {
	var m archivePolicy
	if err := json.Unmarshal(data, &m); err != nil {
		return err
	}
	if !full {
		// Older jobs omit the expectation. Native import checks their disk version.
		if expected == nil && m.Format == "" && m.Tagged == nil && m.Options.Deny == nil {
			return nil
		}
		return checkDiskPolicy(data, expected)
	}
	if m.Options.Deny != nil || m.Version != nil || (expected != nil && !expected.Unmarked) {
		return fmt.Errorf("full checkpoint cannot carry extended outbound policy")
	}
	if expected == nil {
		return nil
	}
	var memory struct {
		Disabled bool `json:"outbound_disabled"`
	}
	if err := json.Unmarshal(m.Memory, &memory); err != nil {
		return err
	}
	return m.compare(expected, memory.Disabled)
}

func (m archivePolicy) compare(expected *dto.OutboundNetworkPolicy, disabled bool) error {
	var deny []string
	if m.Options.Deny != nil && (json.Unmarshal(m.Options.Deny, &deny) != nil || deny == nil) {
		return fmt.Errorf("invalid disk exclusions")
	}
	network := sdk.OutboundNetworkInfo{Mode: sdk.NetworkModeDisabled, DenyNet: deny}
	if !disabled && string(m.Options.Network) != `"Disabled"` {
		var value struct {
			Enabled *struct {
				Allows []string `json:"allow_net"`
			}
		}
		if json.Unmarshal(m.Options.Network, &value) != nil || value.Enabled == nil || value.Enabled.Allows == nil {
			return fmt.Errorf("incomplete archive network")
		}
		network.Mode = sdk.NetworkModeEnabled
		network.AllowNet = value.Enabled.Allows
	}
	if !expected.Matches(&sdk.NetworkInfo{Outbound: network}) {
		return fmt.Errorf("archive outbound policy mismatch")
	}
	return nil
}
