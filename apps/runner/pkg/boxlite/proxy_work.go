// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0
package boxlite

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"strings"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/boxlite-ai/runner/pkg/checkpoint"
)

type v2LaunchKey struct{}
type v2Launch struct{ owner checkpoint.ProxyBoot }

// RunnerCreate stores this identity in the same transaction as the disk.
// A crash before the lease journal is written must not orphan the allocation.
func allocationKey(owner checkpoint.ProxyBoot) string {
	data, _ := json.Marshal([4]string{owner.Box, owner.Runner, owner.Epoch, owner.Attempt})
	return "proxy/" + string(data)
}

// Only the V2 executor opts into managed direct networking. Neither JSON
// request bodies nor public metadata can select the native start method.
func DirectV2(ctx context.Context) context.Context {
	return context.WithValue(ctx, v2LaunchKey{}, (*v2Launch)(nil))
}

func (v *v2Launch) claim(l *checkpoint.TargetLease, native string) error {
	v.owner.Native = native
	return l.ClaimProxyBoot(v.owner)
}

func startNative(ctx context.Context, bx *sdk.Box, limits dto.BootLimits) error {
	if _, ok := ctx.Value(v2LaunchKey{}).(*v2Launch); !ok {
		cpus, memoryMiB := bootReservation(limits)
		return bx.StartWithLimits(ctx, cpus, memoryMiB)
	}
	command, err := WithBootLimits(json.RawMessage(`{"operation":"direct"}`), limits)
	if err != nil {
		return err
	}
	_, err = bx.RunnerProxy(ctx, command)
	return err
}

// WithBootLimits carries the same trusted startup reservation across the
// native proxy boundary for both fresh disks and restarts.
func WithBootLimits(raw json.RawMessage, limits dto.BootLimits) (json.RawMessage, error) {
	var command map[string]json.RawMessage
	if json.Unmarshal(raw, &command) != nil || command == nil {
		return nil, checkpoint.ErrProxyOwner
	}
	cpus, memoryMiB := bootReservation(limits)
	reservation, err := json.Marshal(struct {
		CPUs      uint8  `json:"cpus"`
		MemoryMiB uint32 `json:"memory_mib"`
	}{cpus, memoryMiB})
	if err != nil {
		return nil, err
	}
	command["limits"] = reservation
	return json.Marshal(command)
}

var inspect = json.RawMessage(`{"operation":"inspect"}`)

func (c *Client) ProxyProof(ctx context.Context, id string) (json.RawMessage, error) {
	lease, err := c.lockCheckpointTarget(ctx, id)
	if err != nil {
		return nil, err
	}
	defer lease.Close()
	bx, err := c.getOrFetchBox(ctx, id)
	if err != nil {
		return nil, err
	}
	return bx.RunnerProxy(ctx, inspect)
}

type ProxyTicket struct {
	Box          string `json:"boxId"`
	Organization string `json:"organizationId"`
	Runner       string `json:"runnerId"`
	Attempt      string `json:"attempt"`
}

type proxyOwner struct {
	Runner       string
	Organization string
	Attempt      string
	Gate         struct{ Epoch, Generation string }
}

type ProxyCommand struct {
	Operation            string
	Owner                json.RawMessage
	Predecessor          json.RawMessage
	Disk                 json.RawMessage
	Expected             json.RawMessage
	Preserve             bool
	Runner, Organization string
	Gate                 struct{ Epoch, Generation string }
}

func (t ProxyTicket) validate(cmd ProxyCommand) (checkpoint.ProxyBoot, error) {
	var zero checkpoint.ProxyBoot
	if t.Box == "" || strings.ContainsAny(t.Box, "/\\") || strings.Contains(t.Box, "..") || t.Attempt == "" || t.Runner == "" || t.Organization == "" {
		return zero, checkpoint.ErrProxyOwner
	}
	if cmd.Operation == "inspect" {
		return zero, nil
	}
	var owner proxyOwner
	if cmd.Operation == "boot" {
		owner = proxyOwner{cmd.Runner, cmd.Organization, cmd.Gate.Generation, cmd.Gate}
	} else if json.Unmarshal(cmd.Owner, &owner) != nil {
		return zero, checkpoint.ErrProxyOwner
	}
	if owner.Runner != t.Runner || owner.Organization != t.Organization || owner.Attempt != t.Attempt || owner.Gate.Epoch == "" || owner.Gate.Generation == "" {
		return zero, checkpoint.ErrProxyOwner
	}
	return checkpoint.ProxyBoot{Box: t.Box, Runner: t.Runner, Attempt: t.Attempt, Epoch: owner.Gate.Epoch}, nil
}

func (cmd ProxyCommand) confirmBoot(lease *checkpoint.TargetLease, boot checkpoint.ProxyBoot) error {
	var installed proxyOwner
	if json.Unmarshal(cmd.Owner, &installed) != nil {
		return checkpoint.ErrProxyOwner
	}
	// A later route update has its own attempt but retains the boot generation.
	boot.Attempt = installed.Gate.Generation
	return lease.ConfirmInstalledBoot(boot)
}

func (c *Client) RunProxy(ctx context.Context, t ProxyTicket, raw json.RawMessage, create *dto.CreateBoxDTO, metadata map[string]string) (json.RawMessage, error) {
	var cmd ProxyCommand
	if json.Unmarshal(raw, &cmd) != nil {
		return nil, checkpoint.ErrProxyOwner
	}
	owner, err := t.validate(cmd)
	if err != nil {
		return nil, err
	}
	if create != nil {
		if cmd.Operation != "boot" || create.Id != t.Box {
			return nil, checkpoint.ErrProxyOwner
		}
		// Only the first delivery allocates a fresh native disk. A redelivery
		// must match the durable lease record before it can touch that disk.
		_, lookup := c.nativeBoxInfo(ctx, t.Box)
		if sdk.IsNotFound(lookup) {
			skip := true
			create.SkipStart = &skip
			launch := &v2Launch{owner: owner}
			if _, _, err = c.Create(context.WithValue(ctx, v2LaunchKey{}, launch), *create); err != nil {
				return nil, err
			}
		} else if lookup != nil {
			return nil, lookup
		}
	}
	lease, err := c.lockCheckpointTarget(ctx, t.Box)
	if err != nil {
		return nil, err
	}
	defer lease.Close()
	if cmd.Operation == "retire" {
		return c.retireProxy(ctx, lease, t, cmd, owner)
	}
	bx, err := c.getOrFetchBox(ctx, t.Box)
	if err != nil {
		return nil, err
	}
	owner.Native = bx.ID()
	if cmd.Operation == "stop" || cmd.Operation == "apply" {
		if err = cmd.confirmBoot(lease, owner); err != nil {
			return nil, err
		}
	}
	reclaimLogs := func() {}
	switch cmd.Operation {
	case "abort_update":
		proof, e := bx.RunnerProxy(ctx, raw)
		if e != nil {
			return nil, e
		}
		var result struct{ Stopped bool }
		if json.Unmarshal(proof, &result) != nil {
			return nil, checkpoint.ErrProxyOwner
		}
		if !result.Stopped {
			// The grant never reached this boot. The primary verifies the
			// complete live predecessor, including rules and relay identity.
			return proof, nil
		}
		// A stopped abort can be the only proof of exit when the update
		// never arrived. The next boot still needs the original claim settled.
		if err = cmd.confirmBoot(lease, owner); err != nil {
			return nil, err
		}
		c.evictBox(t.Box, bx)
		return json.Marshal(map[string]any{"box_id": t.Box, "owner": cmd.Owner, "outcome": "aborted",
			"predecessor": cmd.Predecessor, "policy": cmd.Expected})
	case "boot":
		if create != nil {
			existing, e := lease.ProxyBootFor(t.Box, t.Runner, owner.Epoch, t.Attempt)
			if e != nil || existing != owner {
				return nil, checkpoint.ErrProxyOwner
			}
		}
		if err = lease.ClaimProxyBoot(owner); err != nil {
			return nil, err
		}
		if create == nil {
			if err = c.ensureVolumeMountsFromMetadata(ctx, t.Box, metadata); err != nil {
				return nil, err
			}
		}
		bx, reclaimLogs, err = c.PrepareBoxForBoot(ctx, t.Box)
		if err != nil {
			return nil, err
		}
	case "stop", "verify_exit":
		if _, err = bx.RunnerProxy(ctx, raw); err != nil {
			return nil, err
		}
		outcome := "stopped"
		if cmd.Operation == "verify_exit" {
			if err = cmd.confirmBoot(lease, owner); err != nil {
				return nil, err
			}
			outcome = "exited"
		}
		c.evictBox(t.Box, bx)
		return json.Marshal(map[string]any{"box_id": t.Box, "owner": cmd.Owner, "outcome": outcome})
	case "inspect", "apply", "gate":
	default:
		return nil, checkpoint.ErrProxyOwner
	}
	// A previous operation may have installed successfully and lost only
	// its reply. Inspect never reopens a route or transmits credentials.
	proof, err := bx.RunnerProxy(ctx, raw)
	if err != nil {
		reclaimLogs()
		if cmd.Operation != "inspect" {
			return bx.RunnerProxy(ctx, inspect)
		}
	}
	return proof, err
}

func (c *Client) retireProxy(ctx context.Context, l *checkpoint.TargetLease, t ProxyTicket, cmd ProxyCommand, owner checkpoint.ProxyBoot) (json.RawMessage, error) {
	record, err := l.ProxyBootFor(t.Box, t.Runner, owner.Epoch, t.Attempt)
	result := map[string]any{"box_id": t.Box, "owner": cmd.Owner, "outcome": "retired"}
	if cmd.Preserve {
		result["preserved"] = true
	} else {
		result["removed"] = true
		result["volumes_removed"] = true
	}
	if errors.Is(err, os.ErrNotExist) && !cmd.Preserve {
		disk, lookup := (nativeCheckpointRecovery{client: c}).Lookup(ctx, t.Box, allocationKey(owner))
		if lookup != nil {
			return nil, checkpoint.ErrProxyOwner
		}
		if disk == nil {
			if _, lookup := c.nativeBoxInfo(ctx, t.Box); !sdk.IsNotFound(lookup) {
				return nil, checkpoint.ErrProxyOwner
			}
			if mounts, e := c.readBoxVolumeMountRecord(t.Box); e != nil || mounts.BoxID != t.Box || len(mounts.Entries) != 0 {
				return nil, checkpoint.ErrProxyOwner
			}
			return json.Marshal(result)
		}
		if disk.State != string(sdk.StateConfigured) || disk.PID != 0 {
			return nil, checkpoint.ErrProxyOwner
		}
		owner.Native = disk.ID
		if err = l.ClaimProxyBoot(owner); err != nil {
			return nil, err
		}
		record = owner
	}
	if cmd.Preserve && (errors.Is(err, os.ErrNotExist) || errors.Is(err, checkpoint.ErrProxyOwner)) {
		// A lost grant leaves the previous boot record in place. Prove the
		// stopped disk without claiming, stopping, or changing its owner.
		bx, e := c.getOrFetchBox(ctx, t.Box)
		if e != nil {
			return nil, e
		}
		check, e := json.Marshal(map[string]any{"operation": "check_stopped", "owner": cmd.Owner,
			"predecessor": cmd.Predecessor, "disk": cmd.Disk})
		if e != nil {
			return nil, e
		}
		if _, e = bx.RunnerProxy(ctx, check); e != nil {
			return nil, e
		}
		return json.Marshal(result)
	}
	if err != nil {
		return nil, err
	}
	err = l.RetireProxyBoot(record, func(native string) error {
		bx, e := c.getOrFetchBox(ctx, t.Box)
		if !cmd.Preserve && sdk.IsNotFound(e) {
			return nil
		}
		if e != nil || bx.ID() != native {
			return checkpoint.ErrProxyOwner
		}
		if cmd.Preserve {
			rollback, e := json.Marshal(map[string]any{"operation": "rollback_boot", "owner": cmd.Owner, "predecessor": cmd.Predecessor})
			if e != nil {
				return e
			}
			_, e = bx.RunnerProxy(ctx, rollback)
			if e == nil {
				c.evictBox(t.Box, bx)
			}
			return e
		}
		c.forgetBox(t.Box)
		if err := c.runtime.ForceRemove(ctx, native); err != nil && !sdk.IsNotFound(err) {
			return err
		}
		return nil
	}, func() error {
		if cmd.Preserve {
			return nil
		}
		if _, lookup := c.nativeBoxInfo(ctx, t.Box); !sdk.IsNotFound(lookup) {
			return checkpoint.ErrProxyOwner
		}
		instances, e := c.readFilestoreInstancesFromRecord(t.Box)
		if e != nil {
			return e
		}
		return c.removeBoxVolumeMountRecordLocked(ctx, t.Box, instances)
	})
	if err != nil {
		return nil, err
	}
	return json.Marshal(result)
}

func (c *Client) CommitProxy(ctx context.Context, t ProxyTicket, epoch string) error {
	l, err := c.lockCheckpointTarget(ctx, t.Box)
	if err != nil {
		return err
	}
	defer l.Close()
	owner, err := l.ProxyBootFor(t.Box, t.Runner, epoch, t.Attempt)
	if err != nil {
		return err
	}
	return l.CommitProxyBoot(owner)
}
