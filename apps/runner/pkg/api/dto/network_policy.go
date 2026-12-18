// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package dto

import (
	"bytes"
	"encoding/json"
	"fmt"
	"slices"
	"strings"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/containerd/errdefs"
)

// OutboundNetworkPolicy is shared by create/recovery and runtime replacements.
type OutboundNetworkPolicy struct {
	Mode     boxlite.NetworkMode `json:"mode"`
	AllowNet []string            `json:"allow_net"`
	DenyNet  []string            `json:"deny_net"`
	Unmarked bool                `json:"unmarked,omitempty"`
}

// Preserve omission on PUT. An explicit empty array clears a saved denial.
func (p *OutboundNetworkPolicy) UnmarshalJSON(data []byte) error {
	var wire struct {
		Mode     boxlite.NetworkMode `json:"mode"`
		Allow    json.RawMessage     `json:"allow_net"`
		Deny     json.RawMessage     `json:"deny_net"`
		Unmarked bool                `json:"unmarked"`
	}
	d := json.NewDecoder(bytes.NewReader(data))
	d.DisallowUnknownFields()
	if err := d.Decode(&wire); err != nil {
		return err
	}
	var next OutboundNetworkPolicy
	next.Mode = wire.Mode
	next.Unmarked = wire.Unmarked
	if wire.Allow != nil && (json.Unmarshal(wire.Allow, &next.AllowNet) != nil || next.AllowNet == nil) {
		return fmt.Errorf("allow_net must be an array")
	}
	if wire.Deny != nil && (json.Unmarshal(wire.Deny, &next.DenyNet) != nil || next.DenyNet == nil) {
		return fmt.Errorf("deny_net must be an array")
	}
	*p = next
	return nil
}

// Unmarked jobs carry historical allow lists. Keep their absent deny
// list distinct from the explicit empty list in a marked policy.
func (p OutboundNetworkPolicy) MarshalJSON() ([]byte, error) {
	type wire OutboundNetworkPolicy
	if !p.Unmarked {
		return json.Marshal(wire(p))
	}
	if !p.Complete() {
		return nil, fmt.Errorf("incomplete historical policy")
	}
	return json.Marshal(struct {
		Mode     boxlite.NetworkMode `json:"mode"`
		Allow    []string            `json:"allow_net"`
		Unmarked bool                `json:"unmarked"`
	}{p.Mode, p.AllowNet, true})
}

func (p OutboundNetworkPolicy) Complete() bool {
	if p.Unmarked {
		return p.DenyNet == nil && len(p.AllowNet) > 10
	}
	return p.AllowNet != nil && p.DenyNet != nil
}

func (p OutboundNetworkPolicy) Matches(info *boxlite.NetworkInfo) bool {
	if info == nil {
		return false
	}
	actual := info.Outbound
	extended := !p.Unmarked && (len(p.DenyNet) != 0 || slices.ContainsFunc(p.AllowNet, func(s string) bool { return strings.Contains(s, ":") }))
	return actual.Mode == p.Mode && (actual.DenyNet != nil) == extended &&
		slices.Equal(actual.AllowNet, p.AllowNet) && slices.Equal(actual.DenyNet, p.DenyNet)
}

func (p OutboundNetworkPolicy) Validate() error {
	if len(p.AllowNet) > 64 || len(p.DenyNet) > 64 {
		return errdefs.ErrInvalidArgument.WithMessage("too many outbound rules")
	}
	if p.Mode != boxlite.NetworkModeEnabled && p.Mode != boxlite.NetworkModeDisabled {
		return errdefs.ErrInvalidArgument.WithMessage("invalid outbound mode")
	}
	if p.Mode == boxlite.NetworkModeDisabled && len(p.AllowNet) > 0 {
		return errdefs.ErrInvalidArgument.WithMessage("disabled outbound cannot include allow_net")
	}
	return nil
}
