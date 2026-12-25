// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package checkpoint

import (
	"errors"
	"testing"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/google/uuid"
)

func TestCheckpointFullLostReceiptReusesPendingCandidate(t *testing.T) {
	r, request, native, _ := recoveryHarness(t)
	size := int64(4096)
	request.Kind, request.Archive.Kind, request.Archive.MemorySizeBytes = KindFull, KindFull, &size
	native.importState, native.commitThenErr = "configured", true
	native.importErr = errors.New("lost import receipt")
	if _, err := r.Restore(t.Context(), request, uuid.NewString()); !errors.Is(err, native.importErr) {
		t.Fatalf("first restore: %v", err)
	}
	if native.removes != 0 || native.imports != 1 {
		t.Fatalf("premature cleanup: imports=%d removes=%d", native.imports, native.removes)
	}
	candidate := native.candidates[request.CandidateName()]
	got, err := r.Restore(t.Context(), request, uuid.NewString())
	if err != nil || got.NativeID != candidate.ID || native.imports != 1 || native.removes != 1 {
		t.Fatalf("lost full restore: result=%+v imports=%d removes=%d err=%v", got, native.imports, native.removes, err)
	}
}

func TestCheckpointRestorePendingMemoryAndPolicy(t *testing.T) {
	for _, invalid := range []string{"pending", "running", "pid", "mode", "allow", "marker", "changed request", "none"} {
		t.Run(invalid, func(t *testing.T) {
			r, request, native, _ := recoveryHarness(t)
			size := int64(4096)
			request.Kind, request.Archive.Kind, request.Archive.MemorySizeBytes = KindFull, KindFull, &size
			request.Ordinary = &OrdinaryOutbound{Mode: "disabled", AllowNet: []string{}}
			native.importNetwork = &sdk.NetworkInfo{Outbound: sdk.OutboundNetworkInfo{Mode: "disabled"}}
			native.commitThenErr, native.importErr = true, errors.New("lost receipt")
			if _, err := r.Restore(t.Context(), request, uuid.NewString()); !errors.Is(err, native.importErr) {
				t.Fatal(err)
			}
			candidate := native.candidates[request.CandidateName()]
			switch invalid {
			case "pending":
				candidate.PendingMemory = false
			case "running":
				candidate.State = "running"
			case "pid":
				candidate.PID = 42
			case "mode":
				candidate.Network.Outbound.Mode = "enabled"
			case "allow":
				candidate.Network.Outbound.AllowNet = []string{"untrusted.test"}
			case "marker":
				candidate.Network.Outbound.DenyNet = []string{}
			case "changed request":
				request.Ordinary = nil
			}
			got, err := r.Restore(t.Context(), request, uuid.NewString())
			if invalid == "none" {
				if err != nil || got.NativeID != candidate.ID || native.imports != 1 || native.removes != 1 {
					t.Fatalf("unexpected retry: %+v, %v", got, err)
				}
				return
			}
			if err == nil || native.imports != 1 || native.removes != 0 {
				t.Fatalf("unsafe retry: imports=%d removes=%d err=%v", native.imports, native.removes, err)
			}
		})
	}
}

func TestCheckpointRestoreFreezesHistoricalPort(t *testing.T) {
	r, req, native, _ := recoveryHarness(t)
	rules := []string{"example.org:443"}
	native.importNetwork = &sdk.NetworkInfo{Outbound: sdk.OutboundNetworkInfo{Mode: "enabled", AllowNet: rules}}
	req.Ordinary = &OrdinaryOutbound{Mode: "enabled", AllowNet: rules}
	if _, err := r.Restore(t.Context(), req, uuid.NewString()); err != nil {
		t.Fatal(err)
	}
	req.Ordinary = nil
	req.Outbound = &dto.OutboundNetworkPolicy{Mode: "enabled", AllowNet: rules, DenyNet: []string{}}
	if _, err := r.Restore(t.Context(), req, uuid.NewString()); err == nil || native.imports != 1 || native.removes != 1 {
		t.Fatalf("historical rule reinterpreted during replay: %v", err)
	}
}
