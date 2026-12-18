package boxlite

import (
	"bytes"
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
	return c.AuthorizeEpochControl(ctx, boxID, operation, func(string) (any, error) { return payload, nil })
}

// AuthorizeEpochControl resolves the native allocation before releasing any
// route material. The target cannot be replaced between authorization and use.
func (c *Client) AuthorizeEpochControl(ctx context.Context, boxID string, operation boxlite.ProtectedBootOperation, authorize func(string) (any, error)) (json.RawMessage, string, error) {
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
	payload, err := authorize(box.ID())
	if err != nil {
		return nil, "", err
	}
	receipt, err := box.RunnerProtectedBoot(ctx, operation, payload)
	if err == nil && operation == boxlite.ProtectedOutboundControl {
		owner, direct, err := routeBootAttempt(receipt)
		if err != nil {
			return nil, "", err
		}
		if allocation != nil && ((direct && !allocation.Direct) || (owner != "" && (allocation.Direct || owner != allocation.BootAttempt))) {
			// A settled direct restart keeps its disk but gets a new boot.
			if owner != "" {
				allocation.BootAttempt = owner
			}
			allocation.Direct = direct
			if err := lease.SaveProtectedAllocation(*allocation); err != nil {
				return nil, "", err
			}
		}
		if owner != "" && allocation == nil {
			info, err := box.Info(ctx)
			if err != nil {
				return nil, "", err
			}
			if info.ID != box.ID() || info.Name == "" {
				return nil, "", errProtectedBox
			}
			// Inspection can reconstruct a lost local write after Runtime
			// commits. A read of an ordinary direct Box must stay read-only.
			if err := lease.SaveProtectedAllocation(checkpoint.ProtectedAllocation{
				BoxID: boxID, NativeID: box.ID(), ExistingName: info.Name, CreatorPID: os.Getpid(),
				AttemptID: owner, BootAttempt: owner, Booted: true,
			}); err != nil {
				return nil, "", err
			}
		}
	}
	return receipt, box.ID(), err
}

func routeBootAttempt(receipt json.RawMessage) (string, bool, error) {
	var route struct {
		Epoch   string `json:"epoch"`
		Direct  bool   `json:"settled_direct"`
		Durable struct {
			Binding *struct {
				Epoch string `json:"epoch"`
			} `json:"binding"`
		} `json:"durable"`
		Boot struct {
			Key struct {
				AttemptID string `json:"attempt_id"`
			} `json:"key"`
			Epoch   string `json:"epoch"`
			Outcome string `json:"outcome"`
		} `json:"boot"`
	}
	if err := json.Unmarshal(receipt, &route); err != nil {
		return "", false, errProtectedBox
	}
	if route.Durable.Binding == nil && !route.Direct {
		return "", false, nil
	}
	if route.Epoch == "" || route.Boot.Epoch != route.Epoch ||
		(route.Durable.Binding != nil && (route.Direct || route.Durable.Binding.Epoch != route.Epoch)) ||
		route.Boot.Outcome != "confirmed" || route.Boot.Key.AttemptID == "" {
		return "", false, errProtectedBox
	}
	if route.Direct {
		return "", true, nil
	}
	return route.Boot.Key.AttemptID, false, nil
}

type ProtectedBootAdmission struct {
	RunnerID           string               `json:"runner_id"`
	BoxID              string               `json:"box_id,omitempty"`
	NativeID           string               `json:"native_id"`
	StartClaimed       bool                 `json:"start_claimed"`
	Epoch              string               `json:"epoch"`
	PreserveAllocation bool                 `json:"preserve_allocation,omitempty"`
	Route              *ProtectedProxyRoute `json:"route,omitempty"`
	AppliedCommand     json.RawMessage      `json:"applied_command,omitempty"`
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

// The launch callback receives a mutable route, including a credential pointer.
// Preserve the grant separately so the callback cannot change both sides of the check.
func (route *ProtectedProxyRoute) snapshot() *ProtectedProxyRoute {
	if route == nil {
		return nil
	}
	result := *route
	if route.Credential != nil {
		credential := *route.Credential
		result.Credential = &credential
	}
	return &result
}

func (route *ProtectedProxyRoute) matches(actual ProtectedProxyRoute) bool {
	if route == nil {
		return actual == (ProtectedProxyRoute{})
	}
	if route.Scheme == "" || route.Host == "" || route.Port == 0 ||
		route.Scheme != actual.Scheme || route.Host != actual.Host || route.Port != actual.Port {
		return false
	}
	if route.Credential == nil || actual.Credential == nil {
		return route.Credential == actual.Credential
	}
	return *route.Credential == *actual.Credential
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

// A retirement can finish without calling Runtime. Use only the boot
// identity on that path, never caller-supplied route or credential fields.
type bootIdentity struct {
	RunnerID             string  `json:"runner_id"`
	AttemptID            string  `json:"attempt_id"`
	RegistrationID       *string `json:"registration_id"`
	RegistrationRevision *string `json:"registration_revision"`
	Policy               struct {
		Revision string `json:"revision"`
		Policy   struct {
			dto.OutboundNetworkPolicy
			UDP string `json:"udp,omitempty"`
		} `json:"policy"`
	} `json:"policy"`
}

func checkedRetirementKey(payload any, attempt, runner string) (json.RawMessage, error) {
	data, err := json.Marshal(payload)
	if err != nil {
		return nil, errProtectedBox
	}
	key, err := checkedBootIdentity(data, attempt, runner)
	if err != nil {
		return nil, err
	}
	return json.Marshal(key)
}

func checkedBootIdentity(data []byte, attempt, runner string) (*bootIdentity, error) {
	var key bootIdentity
	decoder := json.NewDecoder(bytes.NewReader(data))
	decoder.DisallowUnknownFields()
	if decoder.Decode(&key) != nil || key.AttemptID != attempt || key.RunnerID == "" ||
		(runner != "" && key.RunnerID != runner) || key.Policy.Revision == "" ||
		(key.RegistrationID == nil) != (key.RegistrationRevision == nil) ||
		(key.RegistrationID != nil && (*key.RegistrationID == "" || *key.RegistrationRevision == "")) ||
		key.Policy.Policy.Validate() != nil {
		return nil, errProtectedBox
	}
	if udp := key.Policy.Policy.UDP; udp != "" && udp != "blocked" && udp != "proxy" {
		return nil, errProtectedBox
	}
	if key.Policy.Policy.AllowNet == nil {
		key.Policy.Policy.AllowNet = []string{}
	}
	return &key, nil
}

// Validate the exact bytes sent to Runtime. A launch callback may construct
// its request after authorization, so checking the outer attempt is insufficient.
func checkedStartPayload(payload any, attempt, runner string, restart bool, route *ProtectedProxyRoute) (json.RawMessage, error) {
	data, err := json.Marshal(payload)
	var request struct {
		ProtectedProxyRoute
		Key        json.RawMessage `json:"key"`
		Restart    bool            `json:"restart"`
		Generation string          `json:"recovery_generation"`
	}
	if err != nil || json.Unmarshal(data, &request) != nil || request.Restart != restart ||
		request.Generation == "" || !route.matches(request.ProtectedProxyRoute) {
		clear(data)
		return nil, errProtectedBox
	}
	key, err := checkedBootIdentity(request.Key, attempt, runner)
	if err != nil || (key.RegistrationID != nil) != (route != nil) {
		clear(data)
		return nil, errProtectedBox
	}
	return data, nil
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
		} else if owner.UnstartedMigration() &&
			(operation == boxlite.ProtectedBootRetire || (operation == boxlite.ProtectedBootStart && hasLaunch && launch.Restart)) {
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
	var retirement json.RawMessage
	if operation == boxlite.ProtectedBootRetire {
		retirement, err = checkedRetirementKey(payload, attempt, grant.RunnerID)
		if err != nil || (grant.BoxID != "" && grant.BoxID != boxID) {
			return nil, errProtectedBox
		}
		// Before start the API may not know the native ID yet. A supplied
		// one must match the reservation, or the receipt after removal.
		// BootAttempt is durable before native launch. A missing start claim
		// cannot prove that this attempt never ran, even on a preserved Box.
		if !grant.StartClaimed && (grant.Epoch != "" || (owner != nil && owner.BootAttempt == attempt)) {
			return nil, errProtectedBox
		}
		expectedID := nativeID
		if proof != nil {
			expectedID = proof.NativeID
		} else if !grant.StartClaimed && owner == nil {
			expectedID, _, err = lease.ClosedAllocationIdentity(attempt)
			if err != nil {
				return nil, err
			}
		}
		if grant.NativeID != "" && grant.NativeID != expectedID {
			return nil, errProtectedBox
		}
		if !grant.StartClaimed && (owner == nil || owner.AttemptID == attempt) {
			grant.NativeID = expectedID
		}
		if proof != nil {
			var saved protectedEvidence
			if json.Unmarshal(proof.Receipt, &saved) != nil || saved.Outcome != "retired" ||
				(!grant.StartClaimed && saved.Epoch != nil) ||
				(grant.Epoch != "" && (saved.Epoch == nil || *saved.Epoch != grant.Epoch)) {
				return nil, errProtectedBox
			}
			prior, err := checkedRetirementKey(saved.Key, attempt, grant.RunnerID)
			if err != nil || !bytes.Equal(prior, retirement) {
				return nil, errProtectedBox
			}
		}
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
				return recordNoSpawnRetirement(lease, attempt, retirement, grant, false)
			}
			return nil, errProtectedBox
		}
		return c.retireAuthorizedAllocation(ctx, lease, boxID, attempt, nativeID, retirement, grant, proof)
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
		if !grant.StartClaimed || grant.BoxID != boxID || grant.RunnerID == "" {
			return nil, errProtectedBox
		}
		authorizedRoute := grant.Route.snapshot()
		if hasLaunch {
			if launch.Payload == nil {
				return nil, errProtectedBox
			}
			payload, err = launch.Payload(grant.Route)
			if err != nil {
				return nil, err
			}
		}
		request, err := checkedStartPayload(payload, attempt, grant.RunnerID, launch.Restart, authorizedRoute)
		if err != nil {
			return nil, err
		}
		defer clear(request)
		payload = request
		if launch.Restart {
			info, err := box.Info(ctx)
			if err != nil {
				return nil, err
			}
			if owner.UnstartedMigration() && info.State == boxlite.StateConfigured {
				if err := c.checkConfiguredAllocation(ctx, info, *owner, false); err != nil {
					return nil, err
				}
				// The migration reserved this disk before the API assigned a boot
				// attempt. Only the local owner can attest the import identity.
				payload = struct {
					MigrationAttempt string          `json:"migration_attempt"`
					Start            json.RawMessage `json:"start"`
				}{owner.AttemptID, request}
			} else if info.State != boxlite.StateStopped {
				return nil, errProtectedBox
			}
			if _, err := c.prepareBoxVolumeMounts(ctx, owner.NativeName(), launch.Volumes, true); err != nil {
				return nil, err
			}
		} else if owner.AttemptID != attempt {
			return nil, errProtectedBox
		}
		owner.BootAttempt = attempt
		owner.Direct = false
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
	lease *checkpoint.TargetLease, attempt string, key json.RawMessage, grant ProtectedBootAdmission,
	allocationClosed bool,
) (json.RawMessage, error) {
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
	boxID, attempt, nativeID string, payload json.RawMessage,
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
	if grant.NativeID == "" {
		return nil, errProtectedBox
	}
	if proof == nil {
		box, err := c.runtime.Get(ctx, nativeID)
		if err != nil {
			return nil, err
		}
		var request any = payload
		if grant.Epoch != "" {
			request = struct {
				Key   json.RawMessage `json:"key"`
				Epoch string          `json:"epoch"`
			}{payload, grant.Epoch}
		}
		receipt, err := box.RunnerProtectedBoot(ctx, boxlite.ProtectedStopAndRetire, request)
		box.Close()
		if err != nil {
			return nil, err
		}
		proof = &checkpoint.ProtectedRetirement{NativeID: nativeID, Receipt: receipt}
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
	if !proof.Complete {
		if err := lease.SaveProtectedRetirement(attempt, *proof); err != nil {
			return nil, err
		}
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
	// A later drain can bring the same Cloud ID back with another native ID.
	// Evict the retired handle while this attempt still owns the target lease.
	c.forgetBox(boxID)
	if err := c.finishAllocationRemoval(ctx, lease, name); err != nil {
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
