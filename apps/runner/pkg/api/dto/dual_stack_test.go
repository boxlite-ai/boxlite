package dto

import (
	"encoding/base64"
	"slices"
	"testing"
)

func TestDualStackPlacement(t *testing.T) {
	for rule, want := range map[string]bool{"example.org:443": false, "[::ffff:192.0.2.1]:80": false, "::ffff:c000:200/120": false, "[2606:4700::/32]:443": true, "2606:4700::1": true} {
		for _, p := range []OutboundNetworkPolicy{{AllowNet: []string{rule}}, {DenyNet: []string{rule}}} {
			if p.RequiresNativeIPv6() != want {
				t.Errorf("unexpected classification of %s", rule)
			}
		}
	}
	t.Setenv("BOXLITE_GUEST_DUAL_STACK", "1")
	t.Setenv("GCP_PROJECT_ID", "project")
	if ValidateNetworkScope() == nil || DualStackReady() {
		t.Fatal("missing managed scope fell back to local")
	}
	t.Setenv(networkEnv, base64.RawURLEncoding.EncodeToString([]byte(`{"stage":"dev","version":1,"runner":"10.0.0.0/16","cloud_run":"10.1.0.0/16","managed_proxy":"10.2.0.0/16","gke_pods":"10.3.0.0/16","gke_services":"10.4.0.0/16","private_services":"10.5.0.0/16"}`)))
	if err := ValidateNetworkScope(); err != nil {
		t.Fatal(err)
	}
	if slices.Contains(LiveCapabilities(append(CompiledCapabilities(), DualStackCapability)), DualStackCapability) {
		t.Fatal("stale capability")
	}
	t.Setenv(networkEnv, "bad")
	if ValidateNetworkScope() == nil {
		t.Fatal("malformed scope")
	}
}
