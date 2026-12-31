// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package dto

import (
	"encoding/json"
	"testing"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
)

func TestOutboundPolicyWire(t *testing.T) {
	for _, input := range []string{`{"allow_net":null}`, `{"deny_net":false}`, `{"deny_net":null}`, `{"unknown":[]}`} {
		var p OutboundNetworkPolicy
		if json.Unmarshal([]byte(input), &p) == nil {
			t.Errorf("accepted %s", input)
		}
	}
	for _, list := range []string{"allow", "deny"} {
		p := OutboundNetworkPolicy{Mode: "enabled", AllowNet: []string{}, DenyNet: []string{}}
		target := &p.AllowNet
		if list == "deny" {
			target = &p.DenyNet
		}
		for range 64 {
			*target = append(*target, "example.org")
		}
		if err := p.Validate(); err != nil {
			t.Fatal(err)
		}
		*target = append(*target, "other.org")
		if err := p.Validate(); err != nil {
			t.Errorf("rejected 65 %s rules: %v", list, err)
		}
	}
	for _, p := range []OutboundNetworkPolicy{{Mode: "unknown"}, {Mode: "disabled", AllowNet: []string{"example.org"}}} {
		if p.Validate() == nil {
			t.Errorf("accepted %+v", p)
		}
	}
}

func TestOutboundPolicyPresenceOnRoundTrip(t *testing.T) {
	p := OutboundNetworkPolicy{Mode: "enabled", Unmarked: true}
	for range 10 {
		p.AllowNet = append(p.AllowNet, "example.org")
	}
	if _, err := json.Marshal(p); err == nil {
		t.Fatal("accepted incomplete historical policy")
	}
	p.AllowNet = append(p.AllowNet, "example.org:443")
	for _, policy := range []OutboundNetworkPolicy{
		p,
		{Mode: "enabled", AllowNet: []string{"[2001:db8::1]:443"}, DenyNet: []string{}},
		{Mode: "enabled", AllowNet: []string{}, DenyNet: []string{"blocked.org"}},
	} {
		data, err := json.Marshal(policy)
		if err != nil {
			t.Fatal(err)
		}
		var decoded OutboundNetworkPolicy
		if err := json.Unmarshal(data, &decoded); err != nil || !decoded.Complete() || decoded.Unmarked != policy.Unmarked {
			t.Fatalf("policy %s: %v", data, err)
		}
		info := &sdk.NetworkInfo{Outbound: sdk.OutboundNetworkInfo{Mode: policy.Mode, AllowNet: policy.AllowNet, DenyNet: policy.DenyNet}}
		if !decoded.Matches(info) || decoded.Matches(nil) {
			t.Fatalf("lost policy %s", data)
		}
		if info.Outbound.DenyNet == nil {
			info.Outbound.DenyNet = []string{}
		} else {
			info.Outbound.DenyNet = nil
		}
		if decoded.Matches(info) {
			t.Fatalf("accepted wrong denial presence for %s", data)
		}
	}
}
