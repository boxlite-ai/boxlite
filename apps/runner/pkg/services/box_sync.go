// Copyright 2025 BoxLite AI (originally Daytona Platforms Inc.
// Modified by BoxLite AI, 2025-2026
// SPDX-License-Identifier: AGPL-3.0

package services

import (
	"context"
	"fmt"
	"log/slog"
	"math"
	"net/http"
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
	observeInventory func([]sdkboxlite.BoxInfo)
	log              *slog.Logger
	boxlite          boxStateReader
	interval         time.Duration
	client           *apiclient.APIClient
	stoppedSynced    bool
}

// localContainerState pairs a box's local runtime state with its durable
// service-level start timestamp from the same BoxInfo snapshot.
type localContainerState struct {
	state enums.BoxState
	// startedAt is non-nil when BoxLite recorded the box entering Running for
	// the current or most recently ended lifecycle. Callers combine it with state
	// before treating it as evidence that the box is running now.
	startedAt  *time.Time
	cpus       float64
	memoryMiB  int
	diskSizeGB uint64
}

type remoteBoxSnapshot struct {
	state     apiclient.BoxState
	cpu       float64
	memoryMiB int
	disk      uint64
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
			state:      blclient.ToBoxState(box.State),
			startedAt:  boxStartedAt(box),
			cpus:       box.CPUs,
			memoryMiB:  box.MemoryMiB,
			diskSizeGB: box.DiskSizeGB,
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
	snapshots, _, err := s.getRemoteBoxSnapshots(ctx, false)
	if err != nil {
		return nil, err
	}
	states := make(map[string]apiclient.BoxState, len(snapshots))
	for id, snap := range snapshots {
		states[id] = snap.state
	}
	return states, nil
}

func (s *BoxSyncService) getRemoteBoxSnapshots(ctx context.Context, includeStopped bool) (map[string]remoteBoxSnapshot, bool, error) {
	remoteBoxes, err := s.fetchRunnerBoxes(ctx, string(apiclient.BOXSTATE_STARTED), true)
	if err != nil {
		return nil, false, fmt.Errorf("failed to get boxes from API: %w", err)
	}

	stoppedFetched := false
	if includeStopped {
		stopped, stoppedErr := s.fetchRunnerBoxes(ctx, string(apiclient.BOXSTATE_STOPPED), true)
		if stoppedErr != nil {
			s.log.WarnContext(ctx, "Stopped box startup query unavailable; will retry next cycle")
		} else {
			for boxId, snap := range stopped {
				remoteBoxes[boxId] = snap
			}
			stoppedFetched = true
		}
	}

	transitional, err := s.fetchRunnerBoxes(
		ctx,
		string(apiclient.BOXSTATE_CREATING)+","+string(apiclient.BOXSTATE_STARTING)+","+string(apiclient.BOXSTATE_ERROR),
		false,
	)
	if err != nil {
		s.log.WarnContext(
			ctx,
			"Transitional box query unavailable; skipping start confirmation this cycle",
			"error", err,
		)
		return remoteBoxes, stoppedFetched, nil
	}
	for boxId, snap := range transitional {
		remoteBoxes[boxId] = snap
	}

	return remoteBoxes, stoppedFetched, nil
}

func (s *BoxSyncService) fetchRunnerBoxes(
	ctx context.Context,
	states string,
	skipReconcilingBoxes bool,
) (map[string]remoteBoxSnapshot, error) {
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

	remoteBoxes := make(map[string]remoteBoxSnapshot, len(boxes))
	for _, box := range boxes {
		if box.Id != "" && box.State != nil {
			remoteBoxes[box.Id] = remoteBoxSnapshot{
				state:     *box.State,
				cpu:       float64(box.Cpu),
				memoryMiB: int(math.Round(float64(box.Memory) * 1024)),
				disk:      uint64(math.Round(float64(box.Disk))),
			}
		}
	}

	return remoteBoxes, nil
}

func (s *BoxSyncService) SyncBoxState(ctx context.Context, boxId string, localState enums.BoxState) error {
	_, err := s.syncBoxStateWithResources(ctx, boxId, localContainerState{state: localState}, false)
	return err
}

func (s *BoxSyncService) syncBoxStateWithResources(
	ctx context.Context,
	boxId string,
	local localContainerState,
	includeResources bool,
) (int, error) {
	dto := apiclient.NewUpdateBoxStateDto(string(s.convertToApiState(local.state)))

	// Carry what the image resolved to, on the one report that says the box is
	// up.
	pulled, owed := s.boxlite.PendingImageReport(boxId)
	carriesReport := owed && local.state == enums.BoxStateStarted
	if carriesReport {
		dto.SetImageDigest(pulled.Digest)
		dto.SetImageSizeBytes(pulled.SizeBytes)
	}
	if includeResources && (local.state == enums.BoxStateStarted || local.state == enums.BoxStateStopped) {
		if local.cpus > 0 {
			dto.SetCpu(float32(local.cpus))
		}
		if local.memoryMiB > 0 {
			dto.SetMemoryMib(int32(local.memoryMiB))
		}
		if local.diskSizeGB > 0 {
			dto.SetDisk(int32(local.diskSizeGB))
		}
	}

	resp, err := s.client.BoxAPI.UpdateBoxState(ctx, boxId).UpdateBoxStateDto(*dto).Execute()
	statusCode := 0
	if resp != nil {
		statusCode = resp.StatusCode
	}
	if err != nil {
		return statusCode, fmt.Errorf("failed to get box %s: %w", boxId, err)
	}

	// Only the push that actually carried it. A box that reaches STOPPED or
	// ERROR before anyone reported its image would otherwise have the report
	// dropped by a push that never contained it.
	if carriesReport {
		s.boxlite.ClearPendingImageReport(boxId)
	}
	return statusCode, nil
}

func resourcesDrifted(local localContainerState, remote remoteBoxSnapshot) bool {
	sameSteadyState := (local.state == enums.BoxStateStarted && remote.state == apiclient.BOXSTATE_STARTED) ||
		(local.state == enums.BoxStateStopped && remote.state == apiclient.BOXSTATE_STOPPED)
	if !sameSteadyState {
		return false
	}
	if local.cpus > 0 && math.Abs(local.cpus-remote.cpu) >= 1e-4 {
		return true
	}
	if local.memoryMiB > 0 && local.memoryMiB != remote.memoryMiB {
		return true
	}
	if local.diskSizeGB > 0 && local.diskSizeGB != remote.disk {
		return true
	}
	return false
}

func (s *BoxSyncService) PerformSync(ctx context.Context) error {
	localStates, err := s.GetLocalContainerStates(ctx)
	if err != nil {
		return fmt.Errorf("failed to get local container states: %w", err)
	}

	remoteSnapshots, stoppedFetched, err := s.getRemoteBoxSnapshots(ctx, !s.stoppedSynced)
	if err != nil {
		return fmt.Errorf("failed to get remote box states: %w", err)
	}

	var freshStates map[string]localContainerState
	var freshErr error
	recheckLoaded := false

	stoppedFailed := false
	syncCount := 0
	for boxId, local := range localStates {
		remote, exists := remoteSnapshots[boxId]
		if !exists {
			continue
		}

		convertedRemoteState := s.convertFromApiState(remote.state)

		// A box this runner just created owes one report of what its image
		// resolved to, and a state mismatch cannot be relied on to carry it:
		// the control plane also learns a box is up by polling this runner, so
		// whichever observation lands first leaves the other with nothing to
		// say. That report is pushed on its own.
		_, owesImageReport := s.boxlite.PendingImageReport(boxId)
		specMismatch := resourcesDrifted(local, remote)

		if specMismatch {
			if !recheckLoaded {
				freshStates, freshErr = s.GetLocalContainerStates(ctx)
				recheckLoaded = true
			}
			if freshErr != nil {
				s.log.ErrorContext(ctx, "Failed to recheck local container states for resource drift", "boxId", boxId, "error", freshErr)
				if remote.state == apiclient.BOXSTATE_STOPPED {
					stoppedFailed = true
				}
				continue
			}
			freshLocal, ok := freshStates[boxId]
			if !ok {
				continue
			}
			local = freshLocal
			specMismatch = resourcesDrifted(local, remote)
		}

		if local.state != convertedRemoteState || owesImageReport || specMismatch {
			if !s.canReport(local, remote.state) {
				continue
			}

			if local.state != convertedRemoteState {
				s.log.InfoContext(ctx, "State mismatch for box", "boxId", boxId, "localState", local.state, "remoteState", convertedRemoteState)
			} else if specMismatch {
				s.log.InfoContext(ctx, "Resource spec mismatch for box", "boxId", boxId,
					"localCpu", local.cpus, "remoteCpu", remote.cpu,
					"localMemoryMiB", local.memoryMiB, "remoteMemoryMiB", remote.memoryMiB,
					"localDiskGB", local.diskSizeGB, "remoteDiskGB", remote.disk)
			} else {
				s.log.InfoContext(ctx, "Pushing an owed image report for box", "boxId", boxId, "state", local.state)
			}

			statusCode, err := s.syncBoxStateWithResources(ctx, boxId, local, specMismatch)
			if err != nil {
				if remote.state == apiclient.BOXSTATE_ERROR && statusCode == http.StatusBadRequest {
					s.log.WarnContext(ctx, "Control plane rejected error-state reconciliation; skipping until API supports it", "boxId", boxId, "localState", local.state, "statusCode", statusCode)
				} else {
					s.log.ErrorContext(ctx, "Failed to sync state for box", "boxId", boxId, "localState", local.state, "statusCode", statusCode)
				}
				if remote.state == apiclient.BOXSTATE_STOPPED {
					stoppedFailed = true
				}
				continue
			}
			syncCount++
		}
	}

	if stoppedFetched && !stoppedFailed {
		s.stoppedSynced = true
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
// A box the control plane holds in ERROR is reconciled only when the runtime
// proves a clean steady state: STARTED with a recorded StartedAt, or STOPPED.
// Transitional, configured, failed, or unknown local states stay silent.
//
// Every other remote state keeps the long-standing behaviour: the local view
// wins unconditionally.
func (s *BoxSyncService) canReport(local localContainerState, remoteState apiclient.BoxState) bool {
	switch remoteState {
	case apiclient.BOXSTATE_CREATING, apiclient.BOXSTATE_STARTING:
		return local.state == enums.BoxStateStarted && local.startedAt != nil
	case apiclient.BOXSTATE_ERROR:
		return (local.state == enums.BoxStateStarted && local.startedAt != nil) ||
			local.state == enums.BoxStateStopped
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
