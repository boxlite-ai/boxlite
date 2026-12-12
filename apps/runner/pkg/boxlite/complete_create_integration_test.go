//go:build boxlite_dev && boxlite_integration

// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"encoding/json"
	"testing"

	"github.com/boxlite-ai/runner/pkg/api/dto"
)

func TestIntegrationCompleteCreateReturnsExactLiveProof(t *testing.T) {
	const target = "complete-live-proof"
	ctx := t.Context()
	client := completeCreateFixture(t, t.TempDir())
	defer client.Close()
	defer client.Destroy(ctx, target)

	prepared, err := client.PrepareOutboundCreate(ctx, "rev-a",
		json.RawMessage(`{"mode":"enabled","deny_net":["example.test:443"]}`))
	if err != nil {
		t.Fatal(err)
	}
	request := completeCreateRequest(target, prepared)
	request.Attempt.JobID = "job-live-proof"
	request.Attempt.ClaimID = "claim-live-proof"
	result, err := client.CreateCompleteOutbound(ctx, target, request)
	if err != nil || result.Outcome != dto.CompleteCreateInstalled || result.Snapshot == nil ||
		result.Attempt.JobID != request.Attempt.JobID || result.Attempt.ClaimID != request.Attempt.ClaimID ||
		!sameCompleteCreateSnapshot(prepared.Snapshot, *result.Snapshot) {
		status, statusErr := client.CompleteOutboundStatus(ctx, target)
		witness, _ := json.Marshal(status)
		t.Fatalf("running Box must return exact installation proof: result=%+v err=%v status=%s statusErr=%v",
			result, err, witness, statusErr)
	}
	readback, err := client.CancelCompleteOutboundCreate(ctx, target, request.Attempt)
	if err != nil || readback.Outcome != dto.CompleteCreateInstalled || readback.Snapshot == nil ||
		!sameCompleteCreateSnapshot(*result.Snapshot, *readback.Snapshot) {
		t.Fatalf("cancel after a successful create must preserve installation: result=%+v err=%v", readback, err)
	}
}
