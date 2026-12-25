// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package checkpoint

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"reflect"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/boxlite-ai/runner/pkg/storage"
	"github.com/google/uuid"
)

// OrdinaryOutbound carries historical allow rules without a deny-list marker.
type OrdinaryOutbound struct {
	Mode     sdk.NetworkMode `json:"mode"`
	AllowNet []string        `json:"allow_net"`
}

// RestoreRequest is immutable across job attempts. The control plane gives a
// new logical operation a higher target sequence, not merely a new job ID.
type RestoreRequest struct {
	Ordinary    *OrdinaryOutbound          `json:"ordinaryOutbound,omitempty"`
	Outbound    *dto.OutboundNetworkPolicy `json:"outbound,omitempty"`
	OperationID string                     `json:"operationId"`
	Sequence    int64                      `json:"targetSequence"`
	Target      string                     `json:"targetBoxId"`
	Mode        string                     `json:"mode"`
	Kind        string                     `json:"kind,omitempty"`
	Archive     Artifact                   `json:"archive"`
	PlatformEnv map[string]string          `json:"platformEnv"`
}

func (r RestoreRequest) CandidateName() string { return "checkpoint-" + r.OperationID }

// RestoreKey binds the host-created candidate to an immutable request across job attempts.
func (r RestoreRequest) RestoreKey() string {
	return fmt.Sprintf("%s/%d/%s", r.Target, r.Sequence, r.OperationID)
}

func (r RestoreRequest) withNormalizedKinds() RestoreRequest {
	r.Archive.Kind = r.Archive.NormalizedKind()
	if r.Kind == "" {
		r.Kind = r.Archive.Kind
	}
	return r
}

func (r RestoreRequest) validate() error {
	if r.Ordinary != nil && (r.Outbound != nil || r.Ordinary.AllowNet == nil || r.expectedPolicy().Validate() != nil) {
		return fmt.Errorf("invalid ordinary checkpoint policy")
	}
	if r.Outbound != nil && (r.Archive.NormalizedKind() != KindDisk || !r.Outbound.Complete() || r.Outbound.Validate() != nil) {
		return fmt.Errorf("invalid extended checkpoint policy")
	}
	id, err := uuid.Parse(r.OperationID)
	if err != nil || id.String() != r.OperationID || r.Sequence <= 0 || r.Sequence > 1<<53-1 || r.Target == "" {
		return fmt.Errorf("invalid checkpoint operation identity")
	}
	if r.Mode != "create" && r.Mode != "recover" {
		return fmt.Errorf("checkpoint operation must create or recover a target")
	}
	if err := validateReference(r.Archive.Reference); err != nil {
		return err
	}
	if !validKind(r.Kind) || (r.Kind != "" && r.Kind != r.Archive.NormalizedKind()) {
		return fmt.Errorf("invalid checkpoint restore kind %q for archive kind %q", r.Kind, r.Archive.Kind)
	}
	if err := validateMemorySize(r.Archive.NormalizedKind(), r.Archive.MemorySizeBytes); err != nil {
		return err
	}
	if r.Archive.SizeBytes <= 0 || !sha256Digest(r.Archive.SHA256) || !pinnedImage(r.Archive.PinnedImage) {
		return fmt.Errorf("invalid checkpoint operation archive")
	}
	if r.PlatformEnv["BOXLITE_BOX_ID"] != r.Target {
		return fmt.Errorf("checkpoint platform identity does not match its target")
	}
	return nil
}

type NativeBox struct {
	PendingMemory bool
	Network       *sdk.NetworkInfo
	ID            string
	State         string
	PID           int
}

type RecoveryBackend interface {
	Lookup(ctx context.Context, target, restoreKey string) (*NativeBox, error)
	Remove(context.Context, string) error
	Import(context.Context, *DownloadedArchive, map[string]string, string) (string, error)
}

type RestoreResult struct {
	OperationID string `json:"operationId"`
	Sequence    int64  `json:"targetSequence"`
	NativeID    string `json:"nativeId"`
}

// Restorer imports a candidate before publishing it and removing its predecessor.
// Lifecycle calls sharing Operations cannot run inside the replacement window.
type Restorer struct {
	Operations Operations
	Artifacts  Artifacts
	Store      storage.ArchiveStore
	Backend    RecoveryBackend
}

func (r Restorer) Restore(ctx context.Context, request RestoreRequest, attemptID string) (RestoreResult, error) {
	if err := request.validate(); err != nil {
		return RestoreResult{}, err
	}
	id, err := uuid.Parse(attemptID)
	if err != nil || id.String() != attemptID || r.Backend == nil {
		return RestoreResult{}, fmt.Errorf("checkpoint restore requires a valid attempt and backend")
	}
	// Freeze maps before handing accepted work to another goroutine.
	data, err := json.Marshal(request)
	if err != nil {
		return RestoreResult{}, err
	}
	if len(data) > 60*1024 {
		return RestoreResult{}, fmt.Errorf("checkpoint restore request is too large")
	}
	var ownedRequest RestoreRequest
	if err := json.Unmarshal(data, &ownedRequest); err != nil {
		return RestoreResult{}, err
	}
	request = ownedRequest
	lease, err := r.Operations.Lock(ctx, request.Target)
	if err != nil {
		return RestoreResult{}, err
	}
	if err := ctx.Err(); err != nil {
		lease.Close()
		return RestoreResult{}, err
	}
	type outcome struct {
		result RestoreResult
		err    error
	}
	done := make(chan outcome, 1)
	go func() {
		defer lease.Close()
		result, err := r.restore(context.WithoutCancel(ctx), lease, request, attemptID)
		done <- outcome{result, err}
	}()
	select {
	case completed := <-done:
		return completed.result, completed.err
	case <-ctx.Done():
		// The worker owns the target and download until native
		// work and its journal update complete. No orphan cleanup removes it.
		return RestoreResult{}, ctx.Err()
	}
}

func (r Restorer) restore(ctx context.Context, lease *TargetLease, request RestoreRequest, attemptID string) (_ RestoreResult, err error) {
	record, err := lease.read()
	if err != nil {
		return RestoreResult{}, err
	}
	if record != nil {
		if record.Retired {
			return RestoreResult{}, fmt.Errorf("checkpoint target was deleted")
		}
		previous := record.Request
		if request.Sequence < previous.Sequence || (request.Sequence == previous.Sequence && request.OperationID != previous.OperationID) {
			return RestoreResult{}, fmt.Errorf("stale checkpoint operation")
		}
		if request.OperationID == previous.OperationID {
			if !reflect.DeepEqual(request.withNormalizedKinds(), previous.withNormalizedKinds()) || record.Stage == "invalidated" {
				return RestoreResult{}, fmt.Errorf("checkpoint operation changed or was invalidated")
			}
		} else {
			if record.Stage != "accepted" && record.Stage != "invalidated" && record.Stage != "preparing" {
				return RestoreResult{}, fmt.Errorf("previous checkpoint operation has unfinished work")
			}
			record = &restoreRecord{Version: 1, Request: request, Stage: "preparing", PublishedID: record.PublishedID, RollbackIDs: record.RollbackIDs}
		}
	}
	current, err := r.Backend.Lookup(ctx, request.Target, "")
	if err != nil {
		return RestoreResult{}, err
	}
	if record == nil || record.Stage == "preparing" && record.PredecessorID == "" {
		if request.Mode == "create" && current != nil {
			return RestoreResult{}, fmt.Errorf("checkpoint create target already exists")
		}
		if request.Mode == "recover" && current == nil {
			return RestoreResult{}, fmt.Errorf("checkpoint recovery target does not exist")
		}
		if record == nil {
			record = &restoreRecord{Version: 1, Request: request, Stage: "preparing"}
		}
		if current != nil {
			record.PredecessorID = current.ID
		}
	} else if record.Stage == "accepted" {
		if current == nil || current.ID != record.AcceptedID || !request.matchesPolicy(current) {
			return RestoreResult{}, fmt.Errorf("accepted checkpoint target was replaced or removed")
		}
		return result(*record), nil
	} else if record.Stage == "removing" {
		return r.finish(ctx, lease, record)
	}
	if current != nil {
		if current.ID != record.PredecessorID {
			return RestoreResult{}, fmt.Errorf("another native box owns the checkpoint target")
		}
		if current.PID != 0 || (current.State != "stopped" && current.State != "failed") {
			return RestoreResult{}, fmt.Errorf("checkpoint recovery requires a stopped or failed target")
		}
	}
	if err := lease.write(*record); err != nil {
		return RestoreResult{}, err
	}
	// The name locates a possible interrupted import. Only its persisted origin
	// can authorize replay, even when the original native reply was lost.
	candidateName := request.CandidateName()
	candidate, err := r.Backend.Lookup(ctx, candidateName, request.RestoreKey())
	if err != nil {
		return RestoreResult{}, err
	}
	if candidate != nil && record.Stage != "importing" {
		return RestoreResult{}, fmt.Errorf("checkpoint candidate exists before import")
	}
	if candidate == nil {
		download, downloadErr := r.Artifacts.Download(ctx, request.Archive, attemptID, r.Store)
		if downloadErr != nil {
			return RestoreResult{}, downloadErr
		}
		defer func() { err = errors.Join(err, download.Close()) }()
		record.Stage = "importing"
		if err := lease.write(*record); err != nil {
			return RestoreResult{}, err
		}
		download.RestoreKey = request.RestoreKey()
		download.Expected = request.expectedPolicy()
		nativeID, importErr := r.Backend.Import(ctx, download, request.PlatformEnv, candidateName)
		if importErr != nil {
			return RestoreResult{}, fmt.Errorf("checkpoint import failed; original box retained: %w", importErr)
		}
		candidate, err = r.Backend.Lookup(ctx, candidateName, request.RestoreKey())
		if err != nil {
			return RestoreResult{}, fmt.Errorf("cannot verify imported candidate: %w", err)
		}
		if candidate == nil || candidate.ID != nativeID {
			return RestoreResult{}, fmt.Errorf("cannot verify imported candidate")
		}
	}
	if !request.matchesPolicy(candidate) {
		return RestoreResult{}, fmt.Errorf("checkpoint candidate outbound mismatch")
	}
	full := request.Archive.NormalizedKind() == KindFull
	expectedState := "stopped"
	if full {
		expectedState = "configured"
	}
	if candidate.ID == "" || candidate.ID == record.PredecessorID || candidate.PID != 0 ||
		candidate.State != expectedState || candidate.PendingMemory != full {
		return RestoreResult{}, fmt.Errorf("checkpoint import returned an invalid native identity")
	}
	// Publish only a completed import. If synchronization fails after rename,
	// retries read the actual record; no error path here removes the predecessor.
	record.AcceptedID, record.PublishedID, record.Stage = candidate.ID, candidate.ID, "removing"
	if err := lease.write(*record); err != nil {
		return RestoreResult{}, fmt.Errorf("checkpoint imported as %s but completion recording failed: %w", candidate.ID, err)
	}
	return r.finish(ctx, lease, record)
}

func (r RestoreRequest) expectedPolicy() *dto.OutboundNetworkPolicy {
	if r.Ordinary != nil {
		return &dto.OutboundNetworkPolicy{Mode: r.Ordinary.Mode, AllowNet: r.Ordinary.AllowNet, Unmarked: true}
	}
	return r.Outbound
}

func (r RestoreRequest) matchesPolicy(box *NativeBox) bool {
	policy := r.expectedPolicy()
	if policy == nil {
		return box.Network == nil || box.Network.Outbound.DenyNet == nil
	}
	return policy.Matches(box.Network)
}

func (r Restorer) finish(ctx context.Context, lease *TargetLease, record *restoreRecord) (RestoreResult, error) {
	current, err := r.Backend.Lookup(ctx, record.Request.Target, "")
	if err != nil {
		return RestoreResult{}, fmt.Errorf("published checkpoint target is unavailable: %w", err)
	}
	if current == nil || current.ID != record.AcceptedID || !record.Request.matchesPolicy(current) {
		return RestoreResult{}, fmt.Errorf("published checkpoint target does not match the accepted import")
	}
	if record.PredecessorID != "" {
		previous, err := r.Backend.Lookup(ctx, record.PredecessorID, "")
		if err != nil {
			return RestoreResult{}, err
		}
		if previous != nil && previous.ID == record.PredecessorID {
			if err := r.Backend.Remove(ctx, record.PredecessorID); err != nil {
				return RestoreResult{}, fmt.Errorf("checkpoint predecessor cleanup failed: %w", err)
			}
		}
	}
	record.Stage = "accepted"
	if err := lease.write(*record); err != nil {
		return RestoreResult{}, fmt.Errorf("checkpoint completion recording failed: %w", err)
	}
	return result(*record), nil
}

func result(record restoreRecord) RestoreResult {
	return RestoreResult{OperationID: record.Request.OperationID, Sequence: record.Request.Sequence, NativeID: record.AcceptedID}
}
