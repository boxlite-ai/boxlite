// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"strings"
	"testing"

	"github.com/boxlite-ai/runner/pkg/api/dto"
)

func TestDiskPolicyRequiresTaggedMatchingOptions(t *testing.T) {
	const original = `{"format":"disk","format_version":8,"box_options":{"network":{"Enabled":{"allow_net":["example.org:443"]}},"deny_net":[]}}`
	policy := &dto.OutboundNetworkPolicy{Mode: "enabled", AllowNet: []string{"example.org:443"}, DenyNet: []string{}}
	if err := checkDiskPolicy([]byte(original), policy); err != nil {
		t.Fatal(err)
	}
	if err := checkDiskPolicy([]byte(original), nil); err == nil {
		t.Fatal("ordinary job accepted tagged archive")
	}
	for _, bad := range []string{
		strings.Replace(original, `"format":"disk","format_version"`, `"version"`, 1),
		strings.Replace(original, `,"deny_net":[]`, "", 1),
		strings.Replace(original, "443", "80", 1),
		strings.Replace(original, "[]", `["other.example"]`, 1),
		strings.Replace(original, "[]", "null", 1),
		strings.Replace(original, `"disk"`, `"full"`, 1),
	} {
		if checkDiskPolicy([]byte(bad), policy) == nil {
			t.Fatalf("accepted %s", bad)
		}
	}
	for _, version := range []string{"1", "7"} {
		if err := checkDiskPolicy([]byte(`{"version":`+version+`}`), nil); err != nil {
			t.Fatal(err)
		}
	}
}
