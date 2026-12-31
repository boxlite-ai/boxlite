// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package dto

import (
	"encoding/json"
	"testing"
)

// The Runner HTTP API must not be able to set the platform policy, whatever
// spelling it uses; only a trusted job payload reaches the field.
func TestCreateBoxDTOIgnoresNetworkRateLimitOnTheWire(t *testing.T) {
	for _, body := range []string{
		`{"id":"b","networkRateLimit":{"txKbps":1}}`,
		`{"id":"b","NetworkRateLimit":{"txKbps":1}}`,
		`{"id":"b","network_rate_limit":{"tx_kbps":1}}`,
	} {
		var request CreateBoxDTO
		if err := json.Unmarshal([]byte(body), &request); err != nil {
			t.Fatal(err)
		}
		if request.NetworkRateLimit != nil {
			t.Errorf("%s set the platform policy to %+v", body, request.NetworkRateLimit)
		}
	}
	encoded, err := json.Marshal(CreateBoxDTO{Id: "b", NetworkRateLimit: &NetworkRateLimitDTO{TxKbps: 1}})
	if err != nil {
		t.Fatal(err)
	}
	plain, err := json.Marshal(CreateBoxDTO{Id: "b"})
	if err != nil {
		t.Fatal(err)
	}
	if string(encoded) != string(plain) {
		t.Fatalf("marshalled request leaks the policy: %s", encoded)
	}
}

func TestNetworkRateLimitDTOValidate(t *testing.T) {
	for _, tc := range []struct {
		name   string
		policy NetworkRateLimitDTO
		valid  bool
	}{
		{"full", NetworkRateLimitDTO{TxKbps: 100, RxKbps: 200, TxBurstBytes: 1, RxBurstBytes: 1, MaxNewCps: 1, CpsBurst: 1}, true},
		{"pps and connections alone", NetworkRateLimitDTO{TxPps: 15000, MaxActiveConnections: 1024}, true},
		{"tx burst without tx bandwidth", NetworkRateLimitDTO{TxBurstBytes: 1}, false},
		{"rx burst with only tx bandwidth", NetworkRateLimitDTO{TxKbps: 100, RxBurstBytes: 1}, false},
		{"cps burst without cps", NetworkRateLimitDTO{CpsBurst: 64}, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			if err := tc.policy.Validate(); (err == nil) != tc.valid {
				t.Fatalf("Validate() = %v, want valid=%t", err, tc.valid)
			}
		})
	}
	var absent *NetworkRateLimitDTO
	if err := absent.Validate(); err != nil || !absent.IsUnlimited() {
		t.Fatalf("absent policy: err=%v unlimited=%t", err, absent.IsUnlimited())
	}
	shaped := NetworkRateLimitDTO{RxPps: 1}
	if shaped.IsUnlimited() {
		t.Fatal("rx packet rate must not be unlimited")
	}
}
