// Copyright 2025 BoxLite AI (originally Daytona Platforms Inc.
// Modified by BoxLite AI, 2025-2026
// SPDX-License-Identifier: AGPL-3.0

package services

import (
	"context"
	"fmt"
	"log/slog"
	"time"

	apiclient "github.com/boxlite-ai/boxlite/libs/api-client-go"
	sdkboxlite "github.com/boxlite-ai/boxlite/sdks/go"
	runnerapiclient "github.com/boxlite-ai/runner/pkg/apiclient"
	blclient "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/boxlite-ai/runner/pkg/models/enums"
)

// boxStateReader is the slice of the BoxLite client this service needs, kept
// narrow so the sync loop can be exercised without a live runtime.
type boxStateReader interface {
	ListInfo(ctx context.Context) ([]sdkboxlite.BoxInfo, error)
	// What a box this runner created resolved its image to, until reported.
	PendingImageReport(boxId string) (blclient.PulledImage, bool)
	ClearPendingImageReport(boxId string)
}

type BoxSyncServiceConfig struct {
	ObserveInventory func([]sdkboxlite.BoxInfo)
	Logger           *slog.Logger
	Boxlite          *blclient.Client
	Interval         time.Duration
}

type BoxSyncService struct {
	RetryStartupReports func(context.Context)
	observeInventory    func([]sdkboxlite.BoxInfo)
	log                 *slog.Logger
	boxlite             boxStateReader
	interval            time.Duration
	client              *apiclient.APIClient
}

// localContainerState pairs a box's local runtime state with its durable
// service-level start timestamp from the same BoxInfo snapshot.
type localContainerState struct {
	state enums.BoxState
	// startedAt is non-nil when BoxLite recorded the box entering Running for
	// the current or most recently ended lifecycle. Callers combine it with state
	// before treating it as evidence that the box is running now.
	startedAt *time.Time
}

func NewBoxSyncService(config BoxSyncServiceConfig) *BoxSyncService {
	return &BoxSyncService{
		observeInventory: config.ObserveInventory,
		log:              config.Logger.With(slog.String("component", "box_sync_service")),
		boxlite:          config.Boxlite,
		interval:         config.Interval,
	}
}

func (s *BoxSyncService) GetLocalContainerStates(ctx context.Context) (map[string]localContainerState, error) {
	boxes, err := s.boxlite.ListInfo(ctx)
	if err != nil {
		return nil, fmt.Errorf("failed to list boxes: %w", err)
	}

	if s.observeInventory != nil {
		s.observeInventory(boxes)
	}

	boxStates := make(map[string]localContainerState, len(boxes))
	for _, box := range boxes {
		boxId := box.Name
		if boxId == "" {
			boxId = box.ID
		}

		boxStates[boxId] = localContainerState{
			state:     blclient.ToBoxState(box.State),
			startedAt: boxStartedAt(box),
		}
	}

	return boxStates, nil
}

// boxStartedAt reports when BoxLite most recently transitioned the box into
// Running for the current or most recently ended lifecycle, or nil when no
// service-level start time was recorded.
//
// BoxLite publishes the timestamp beside the PID and Running state. Recovery
// clears it if it adopts a different PID whose start time is unknown. State
// and timestamp must come from the same `BoxInfo` snapshot so they cannot
// describe two lifecycles.
func boxStartedAt(box sdkboxlite.BoxInfo) *time.Time {
	if box.StartedAt.IsZero() {
		return nil
	}
	startedAt := box.StartedAt
	return &startedAt
}

func (s *BoxSyncService) GetRemoteBoxStates(ctx context.Context) (map[string]apiclient.BoxState, error) {
	remoteBoxes, err := s.fetchRunnerBoxes(ctx, string(apiclient.BOXSTATE_STARTED), true)
	if err != nil {
		return nil, fmt.Errorf("failed to get boxes from API: %w", err)
	}

	// Boxes the control plane still believes are coming up. Fetching them is
	// what lets the existing mismatch loop below repair a startup whose job
	// completion never landed.
	//
	// An API that predates this query rejects the transitional states with a
	// 400. That must not cost us the STARTED reconciliation above, which has
	// worked on its own for far longer — so the failure degrades to "no
	// candidates this tick" instead of failing the whole sync.
	transitional, err := s.fetchRunnerBoxes(
		ctx,
		string(apiclient.BOXSTATE_CREATING)+","+string(apiclient.BOXSTATE_STARTING),
		false,
	)
	if err != nil {
		s.log.WarnContext(
			ctx,
			"Transitional box query unavailable; skipping start confirmation this cycle",
			"error", err,
		)
		return remoteBoxes, nil
	}
	for boxId, state := range transitional {
		remoteBoxes[boxId] = state
	}

	return remoteBoxes, nil
}

func (s *BoxSyncService) fetchRunnerBoxes(
	ctx context.Context,
	states string,
	skipReconcilingBoxes bool,
) (map[string]apiclient.BoxState, error) {
	if s.client == nil {
		client, err := runnerapiclient.GetApiClient()
		if err != nil {
			return nil, fmt.Errorf("failed to get API client: %w", err)
		}
		s.client = client
	}

	boxes, _, err := s.client.BoxAPI.GetBoxesForRunner(ctx).
		States(states).SkipReconcilingBoxes(skipReconcilingBoxes).
		Execute()
	if err != nil {
		return nil, err
	}

	remoteBoxes := make(map[string]apiclient.BoxState, len(boxes))
	for _, box := range boxes {
		if box.Id != "" && box.State != nil {
			remoteBoxes[box.Id] = *box.State
		}
	}

	return remoteBoxes, nil
}

func (s *BoxSyncService) SyncBoxState(ctx context.Context, boxId string, localState enums.BoxState) error {
	dto := apiclient.NewUpdateBoxStateDto(string(s.convertToApiState(localState)))

	// Carry what the image resolved to, on the one report that says the box is
	// up.
	pulled, owed := s.boxlite.PendingImageReport(boxId)
	carriesReport := owed && localState == enums.BoxStateStarted
	if carriesReport {
		dto.SetImageDigest(pulled.Digest)
		dto.SetImageSizeBytes(pulled.SizeBytes)
	}

	_, err := s.client.BoxAPI.UpdateBoxState(ctx, boxId).UpdateBoxStateDto(*dto).Execute()
	if err != nil {
		return fmt.Errorf("failed to get box %s: %w", boxId, err)
	}

	// Only the push that actually carried it. A box that reaches STOPPED or
	// ERROR before anyone reported its image would otherwise have the report
	// dropped by a push that never contained it.
	if carriesReport {
		s.boxlite.ClearPendingImageReport(boxId)
	}
	return nil
}

func (s *BoxSyncService) PerformSync(ctx context.Context) error {
	if s.RetryStartupReports != nil {
		s.RetryStartupReports(ctx)
	}
	localStates, err := s.GetLocalContainerStates(ctx)
	if err != nil {
		return fmt.Errorf("failed to get local container states: %w", err)
	}

	remoteStates, err := s.GetRemoteBoxStates(ctx)
	if err != nil {
		return fmt.Errorf("failed to get remote box states: %w", err)
	}

	syncCount := 0
	for boxId, local := range localStates {
		remoteState, exists := remoteStates[boxId]
		if !exists {
			continue
		}

		convertedRemoteState := s.convertFromApiState(remoteState)

		// A box this runner just created owes one report of what its image
		// resolved to, and a state mismatch cannot be relied on to carry it:
		// the control plane also learns a box is up by polling this runner, so
		// whichever observation lands first leaves the other with nothing to
		// say. That report is pushed on its own.
		_, owesImageReport := s.boxlite.PendingImageReport(boxId)

		if local.state != convertedRemoteState || owesImageReport {
			if !s.canReport(local, remoteState) {
				continue
			}

			if local.state != convertedRemoteState {
				s.log.InfoContext(ctx, "State mismatch for box", "boxId", boxId, "localState", local.state, "remoteState", convertedRemoteState)
			} else {
				s.log.InfoContext(ctx, "Pushing an owed image report for box", "boxId", boxId, "state", local.state)
			}

			err := s.SyncBoxState(ctx, boxId, local.state)
			if err != nil {
				s.log.ErrorContext(ctx, "Failed to sync state for box", "boxId", boxId, "error", err)
				continue
			}
			syncCount++
		}
	}

	if syncCount > 0 {
		s.log.InfoContext(ctx, "Synchronized box states", "syncCount", syncCount)
	}

	return nil
}

// canReport decides whether this runner may state its local view to the
// control plane for a given remote state.
//
// A box the control plane still shows as coming up is reconciled only after
// BoxLite has durably published the service-level start: PID, Running, and
// StartedAt from one BoxInfo snapshot. The timestamp records the transition
// into Running, not readiness or completion of the configured user task.
// Requiring it distinguishes a recorded box start from an incomplete or legacy
// local snapshot while keeping state and timestamp tied to the same lifecycle.
// Every fact comes from one `BoxInfo`, so they cannot describe two lifecycles.
//
// A control plane that already shows the box STARTED is never told Creating:
// a configured-but-never-booted record in a stale snapshot folds into
// Creating, and reporting it would walk the box backwards and raise a false
// pending that blocks destroy. A real runtime exit still reports through —
// Stopped, Stopping, Error carry news even against a remote STARTED.
//
// Every other remote state keeps the long-standing behaviour: the local view
// wins unconditionally.
func (s *BoxSyncService) canReport(local localContainerState, remoteState apiclient.BoxState) bool {
	switch remoteState {
	case apiclient.BOXSTATE_CREATING, apiclient.BOXSTATE_STARTING:
		return local.state == enums.BoxStateStarted && local.startedAt != nil
	case apiclient.BOXSTATE_STARTED:
		return local.state != enums.BoxStateCreating
	default:
		return true
	}
}

func (s *BoxSyncService) StartSyncProcess(ctx context.Context) {
	s.log.InfoContext(ctx, "Starting box sync process")
	go func() {
		err := s.PerformSync(ctx)
		if err != nil {
			s.log.ErrorContext(ctx, "Failed to perform initial sync", "error", err)
		}

		ticker := time.NewTicker(s.interval)
		defer ticker.Stop()

		for {
			select {
			case <-ticker.C:
				err := s.PerformSync(ctx)
				if err != nil {
					s.log.ErrorContext(ctx, "Failed to perform sync", "error", err)
				}
			case <-ctx.Done():
				s.log.InfoContext(ctx, "Box sync service stopped")
				return
			}
		}
	}()
}

func (s *BoxSyncService) convertToApiState(localState enums.BoxState) apiclient.BoxState {
	switch localState {
	case enums.BoxStateCreating:
		return apiclient.BOXSTATE_CREATING
	case enums.BoxStateRestoring:
		return apiclient.BOXSTATE_RESTORING
	case enums.BoxStateDestroyed:
		return apiclient.BOXSTATE_DESTROYED
	case enums.BoxStateDestroying:
		return apiclient.BOXSTATE_DESTROYING
	case enums.BoxStateStarted:
		return apiclient.BOXSTATE_STARTED
	case enums.BoxStateStopped:
		return apiclient.BOXSTATE_STOPPED
	case enums.BoxStateStarting:
		return apiclient.BOXSTATE_STARTING
	case enums.BoxStateStopping:
		return apiclient.BOXSTATE_STOPPING
	case enums.BoxStateError:
		return apiclient.BOXSTATE_ERROR
	default:
		return apiclient.BOXSTATE_UNKNOWN
	}
}

func (s *BoxSyncService) convertFromApiState(apiState apiclient.BoxState) enums.BoxState {
	switch apiState {
	case apiclient.BOXSTATE_CREATING:
		return enums.BoxStateCreating
	case apiclient.BOXSTATE_RESTORING:
		return enums.BoxStateRestoring
	case apiclient.BOXSTATE_DESTROYED:
		return enums.BoxStateDestroyed
	case apiclient.BOXSTATE_DESTROYING:
		return enums.BoxStateDestroying
	case apiclient.BOXSTATE_STARTED:
		return enums.BoxStateStarted
	case apiclient.BOXSTATE_STOPPED:
		return enums.BoxStateStopped
	case apiclient.BOXSTATE_STARTING:
		return enums.BoxStateStarting
	case apiclient.BOXSTATE_STOPPING:
		return enums.BoxStateStopping
	case apiclient.BOXSTATE_ERROR:
		return enums.BoxStateError
	default:
		return enums.BoxStateUnknown
	}
}
