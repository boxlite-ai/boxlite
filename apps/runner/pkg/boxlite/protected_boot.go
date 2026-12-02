package boxlite

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"strings"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/boxlite-ai/runner/pkg/checkpoint"
	"github.com/containerd/errdefs"
)

var errProtectedBox = errors.New("protected Box requires coordinated recovery or removal")

// ControlProtectedEpoch must not wait for a lease holder that may need the API
// Box row lock. Runtime checks the exact Runner, epoch and gate identity.
func (c *Client) ControlProtectedEpoch(ctx context.Context, boxID string, operation boxlite.ProtectedBootOperation, payload any) (json.RawMessage, string, error) {
	lease, err := c.checkpointOperations().TryLock(ctx, boxID)
	if errors.Is(err, checkpoint.ErrTargetBusy) {
		return nil, "", errdefs.ErrUnavailable.WithMessage("protected epoch target is busy")
	}
	if err != nil {
		return nil, "", err
	}
	defer lease.Close()
	if err := lease.CheckIdle(); err != nil {
		return nil, "", err
	}
	allocation, err := lease.ProtectedAllocation()
	if err != nil {
		return nil, "", err
	}
	id, err := c.nativeBoxID(boxID)
	if err != nil {
		return nil, "", err
	}
	box, err := c.runtime.Get(ctx, id)
	if err != nil {
		return nil, "", err
	}
	defer box.Close()
	tag, err := box.RunnerAllocation(ctx)
	if err != nil {
		return nil, "", err
	}
	if allocation != nil {
		if box.ID() != allocation.NativeID || tag != allocation.NativeMarker() {
			return nil, "", errProtectedBox
		}
	} else if tag != "" || strings.HasPrefix(boxID, checkpoint.ProtectedAllocationPrefix) {
		return nil, "", errProtectedBox
	}
	receipt, err := box.RunnerProtectedBoot(ctx, operation, payload)
	return receipt, box.ID(), err
}

type ProtectedBootAdmission struct {
	RunnerID           string               `json:"runner_id"`
	BoxID              string               `json:"box_id,omitempty"`
	OrdinaryCreate     bool                 `json:"ordinary_create,omitempty"`
	NativeID           string               `json:"native_id"`
	StartClaimed       bool                 `json:"start_claimed"`
	Epoch              string               `json:"epoch"`
	PreserveAllocation bool                 `json:"preserve_allocation,omitempty"`
	Route              *ProtectedProxyRoute `json:"route,omitempty"`
}

type ProtectedProxyRoute struct {
	Scheme     string `json:"scheme,omitempty"`
	Host       string `json:"host,omitempty"`
	Port       uint16 `json:"port,omitempty"`
	Credential *struct {
		Username string `json:"username"`
		Password string `json:"password"`
	} `json:"credential,omitempty"`
}

type ProtectedStart struct {
	Payload func(*ProtectedProxyRoute) (any, error)
	Restart bool
	Adopt   bool
	Volumes []dto.VolumeDTO
}

type protectedEvidence struct {
	Key              json.RawMessage `json:"key"`
	Epoch            *string         `json:"epoch"`
	Generation       string          `json:"generation,omitempty"`
	Outcome          string          `json:"outcome"`
	NativeID         string          `json:"nativeId,omitempty"`
	AllocationClosed bool            `json:"allocationClosed,omitempty"`
	NoSpawn          bool            `json:"noSpawn,omitempty"`
}

func (c *Client) AuthorizedProtectedBoot(
	ctx context.Context,
	boxID, attempt string,
	operation boxlite.ProtectedBootOperation,
	payload any,
	authorize func(context.Context, string) (ProtectedBootAdmission, error),
) (json.RawMessage, error) {
	lease, err := c.checkpointOperations().Lock(ctx, boxID)
	if err != nil {
		return nil, err
	}
	defer lease.Close()
	if err := lease.CheckIdle(); err != nil {
		return nil, err
	}
	if operation == boxlite.ProtectedBootStart && c.protectedAllocationStopping.Load() {
		return nil, errdefs.ErrUnavailable.WithMessage("Runner allocations are draining")
	}
	owner, err := lease.ProtectedAllocation()
	if err != nil {
		return nil, err
	}
	proof, err := lease.ProtectedRetirement(attempt)
	if err != nil {
		return nil, err
	}
	var nativeID string
	launch, hasLaunch := payload.(ProtectedStart)
	var existingName string
	if owner != nil {
		if owner.AttemptID == attempt || owner.BootAttempt == attempt {
			nativeID = owner.NativeID
		} else if owner.Booted && (operation == boxlite.ProtectedBootStart || operation == boxlite.ProtectedBootRetire) {
			previous, err := lease.ProtectedRetirement(owner.BootAttempt)
			if err != nil {
				return nil, err
			}
			if previous != nil && previous.Complete && previous.NativeID == owner.NativeID {
				nativeID = owner.NativeID
			}
		}
	} else if operation == boxlite.ProtectedBootStart && hasLaunch && launch.Restart && launch.Adopt && proof == nil {
		id, err := c.nativeBoxID(boxID)
		if err != nil {
			return nil, err
		}
		info, err := c.runtime.GetInfo(ctx, id)
		if err != nil {
			return nil, err
		}
		if info.State != boxlite.StateStopped || info.Name == "" {
			return nil, errProtectedBox
		}
		nativeID, existingName = info.ID, info.Name
	}
	grant, err := authorize(ctx, nativeID)
	if err != nil {
		return nil, err
	}
	if proof != nil && proof.Complete && operation != boxlite.ProtectedBootStart {
		var evidence protectedEvidence
		if err := json.Unmarshal(proof.Receipt, &evidence); err != nil {
			return nil, err
		}
		if operation != boxlite.ProtectedBootRetire || grant.PreserveAllocation || evidence.AllocationClosed {
			return proof.Receipt, nil
		}
	}
	if operation == boxlite.ProtectedBootRetire {
		if owner != nil && owner.BootAttempt != attempt && (owner.BootAttempt != "" || owner.AttemptID != attempt) {
			if owner.AttemptID != attempt && grant.Epoch == "" && nativeID != "" && nativeID == grant.NativeID {
				// A restart records its attempt before native start. Any existing
				// allocation still belongs to the preceding attempt.
				return recordNoSpawnRetirement(lease, attempt, payload, grant, false)
			}
			return nil, errProtectedBox
		}
		return c.retireAuthorizedAllocation(ctx, lease, boxID, attempt, nativeID, payload, grant, proof)
	}
	if proof != nil || nativeID == "" || nativeID != grant.NativeID {
		return nil, errProtectedBox
	}
	box, err := c.runtime.Get(ctx, nativeID)
	if err != nil {
		return nil, err
	}
	defer box.Close()
	tag, err := box.RunnerAllocation(ctx)
	if err != nil {
		return nil, err
	}
	if owner == nil && existingName != "" {
		owner = &checkpoint.ProtectedAllocation{
			BoxID: boxID, AttemptID: attempt, NativeID: nativeID, ExistingName: existingName, CreatorPID: os.Getpid(),
		}
	}
	if owner == nil || box.ID() != nativeID || tag != owner.NativeMarker() {
		return nil, errProtectedBox
	}
	if operation == boxlite.ProtectedBootStart {
		if hasLaunch {
			if launch.Restart {
				info, err := box.Info(ctx)
				if err != nil {
					return nil, err
				}
				if info.State != boxlite.StateStopped {
					return nil, errProtectedBox
				}
				if _, err := c.prepareBoxVolumeMounts(ctx, owner.NativeName(), launch.Volumes, true); err != nil {
					return nil, err
				}
			} else if owner.AttemptID != attempt {
				return nil, errProtectedBox
			}
			payload, err = launch.Payload(grant.Route)
			if err != nil {
				return nil, err
			}
		} else if owner.AttemptID != attempt {
			return nil, errProtectedBox
		}
		owner.BootAttempt = attempt
		if err := lease.SaveProtectedAllocation(*owner); err != nil {
			return nil, err
		}
	}
	result, err := box.RunnerProtectedBoot(ctx, operation, payload)
	if err != nil {
		return nil, err
	}
	var evidence protectedEvidence
	if err := json.Unmarshal(result, &evidence); err != nil {
		return nil, err
	}
	if evidence.Outcome == "confirmed" && !owner.Booted {
		owner.Booted = true
		owner.BootAttempt = attempt
		if err := lease.SaveProtectedAllocation(*owner); err != nil {
			return nil, err
		}
	}
	if evidence.Outcome == "confirmed" {
		c.recordPulledImage(ctx, boxID, box)
	}
	evidence.NativeID = nativeID
	return json.Marshal(evidence)
}

func recordNoSpawnRetirement(
	lease *checkpoint.TargetLease, attempt string, payload any, grant ProtectedBootAdmission,
	allocationClosed bool,
) (json.RawMessage, error) {
	key, err := json.Marshal(payload)
	if err != nil {
		return nil, err
	}
	receipt, err := json.Marshal(protectedEvidence{
		Key: key, Outcome: "retired", NativeID: grant.NativeID, AllocationClosed: allocationClosed, NoSpawn: true,
	})
	if err != nil {
		return nil, err
	}
	err = lease.SaveProtectedRetirement(attempt, checkpoint.ProtectedRetirement{
		NativeID: grant.NativeID, Receipt: receipt, Complete: true,
	})
	return receipt, err
}

func (c *Client) retireAuthorizedAllocation(
	ctx context.Context, lease *checkpoint.TargetLease,
	boxID, attempt, nativeID string, payload any,
	grant ProtectedBootAdmission, proof *checkpoint.ProtectedRetirement,
) (json.RawMessage, error) {
	if !grant.StartClaimed {
		if !grant.PreserveAllocation {
			if err := c.closeProtectedPlaceholder(ctx, lease, boxID, attempt); err != nil {
				return nil, err
			}
		}
		return recordNoSpawnRetirement(lease, attempt, payload, grant, !grant.PreserveAllocation)
	}
	if grant.NativeID == "" || (proof == nil && nativeID != grant.NativeID) {
		return nil, errProtectedBox
	}
	if proof == nil {
		box, err := c.runtime.Get(ctx, nativeID)
		if err != nil {
			return nil, err
		}
		receipt, err := box.RunnerProtectedBoot(ctx, boxlite.ProtectedStopAndRetire, payload)
		box.Close()
		if err != nil {
			return nil, err
		}
		proof = &checkpoint.ProtectedRetirement{NativeID: nativeID, Receipt: receipt}
		if err := lease.SaveProtectedRetirement(attempt, *proof); err != nil {
			return nil, err
		}
	}
	if proof.NativeID != grant.NativeID {
		return nil, errProtectedBox
	}
	var evidence protectedEvidence
	if err := json.Unmarshal(proof.Receipt, &evidence); err != nil {
		return nil, err
	}
	if evidence.Outcome != "retired" || (grant.Epoch != "" && (evidence.Epoch == nil || *evidence.Epoch != grant.Epoch)) {
		return nil, errProtectedBox
	}
	evidence.NativeID = proof.NativeID
	evidence.NoSpawn = evidence.Epoch == nil
	if grant.PreserveAllocation {
		receipt, err := json.Marshal(evidence)
		if err != nil {
			return nil, err
		}
		err = lease.SaveProtectedRetirement(attempt, checkpoint.ProtectedRetirement{
			NativeID: proof.NativeID, Receipt: receipt, Complete: true,
		})
		return receipt, err
	}
	allocation, err := lease.ProtectedAllocation()
	if err != nil {
		return nil, err
	}
	allocationAttempt := attempt
	name := (checkpoint.ProtectedAllocation{BoxID: boxID, AttemptID: attempt}).NativeName()
	if allocation != nil {
		allocationAttempt = allocation.AttemptID
		name = allocation.NativeName()
	}
	if err := lease.CloseProtectedAllocation(allocationAttempt); err != nil {
		return nil, err
	}
	box, err := c.runtime.Get(ctx, proof.NativeID)
	if err == nil {
		if box.ID() != proof.NativeID {
			box.Close()
			return nil, errProtectedBox
		}
		_, err = box.RunnerProtectedBoot(ctx, boxlite.ProtectedRemoveRetiredAllocation, proof.Receipt)
		box.Close()
	}
	if err != nil && !boxlite.IsNotFound(err) {
		return nil, err
	}
	if err := c.confirmNativeAllocationAbsent(ctx, name); err != nil {
		return nil, err
	}
	if err := c.removeBoxVolumeMountRecord(ctx, name); err != nil {
		return nil, err
	}
	if err := confirmAllocationVolumeRecordAbsent(name); err != nil {
		return nil, err
	}
	if err := lease.ClearProtectedAllocation(); err != nil {
		return nil, err
	}
	evidence.AllocationClosed = true
	receipt, err := json.Marshal(evidence)
	if err != nil {
		return nil, err
	}
	err = lease.SaveProtectedRetirement(attempt, checkpoint.ProtectedRetirement{
		NativeID: proof.NativeID, Receipt: receipt, Complete: true,
	})
	return receipt, err
}

// ProtectedBoot shares the admission lease with creation and removal. Runtime
// then acquires the lifecycle lock before admitting or retiring the attempt.
func (c *Client) ProtectedBoot(ctx context.Context, boxID string, operation boxlite.ProtectedBootOperation, payload any) (json.RawMessage, error) {
	lease, err := c.checkpointOperations().Lock(ctx, boxID)
	if err != nil {
		return nil, err
	}
	defer lease.Close()
	if err := lease.CheckIdle(); err != nil {
		return nil, err
	}
	box, err := c.getOrFetchBox(ctx, boxID)
	if err != nil {
		return nil, err
	}
	return box.RunnerProtectedBoot(ctx, operation, payload)
}

func (c *Client) refuseProtectedRemoval(ctx context.Context, ids []string) error {
	for _, id := range ids {
		box, err := c.runtime.Get(ctx, id)
		if boxlite.IsNotFound(err) {
			continue
		}
		if err != nil {
			return err
		}
		protected, err := box.HasRunnerProtection(ctx)
		box.Close()
		if err != nil {
			return err
		}
		if protected {
			return errors.Join(errdefs.ErrFailedPrecondition, errProtectedBox)
		}
	}
	return nil
}
