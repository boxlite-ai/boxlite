// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"context"
	"encoding/json"
	"fmt"
	"path/filepath"
	"slices"
	"strings"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/boxlite-ai/runner/pkg/checkpoint"
)

type migrationSide int

const (
	sourceDisk migrationSide = iota
	targetDisk
)

// Native inspection is local to each host. Only an exact one-to-one match
// with authorized volumes may be removed from the Agent directory check.
func (c *Client) checkMigrationBindings(fields map[string]json.RawMessage, bindings *checkpoint.MigrationBindings, side migrationSide) ([]migrationBind, error) {
	var names, expected []string
	if bindings != nil {
		expected = bindings.SecretNames
	}
	if fields["mounts"] == nil || fields["volumes"] == nil ||
		json.Unmarshal(fields["secretNames"], &names) != nil || !slices.Equal(names, expected) {
		return nil, checkpoint.ErrMigrationMounts
	}
	binds, err := decodeMigrationBinds(fields)
	if err != nil {
		return nil, err
	}
	volumes, err := c.migrationVolumes(bindings)
	if err != nil {
		return nil, err
	}
	for index, want := range volumes {
		i := slices.IndexFunc(binds, func(v migrationBind) bool { return v.Guest == want.mountPath })
		if i < 0 {
			return nil, checkpoint.ErrMigrationMounts
		}
		// Older Runners encoded a writable object-store subpath as a bind
		// of the joined host path. Compare the exact validated path locally.
		// Only the root and guest-resolved subpath are valid on a new disk.
		if side == sourceDisk && bindings.Volumes[index].Filestore == nil &&
			!want.readOnly && want.subPath != "" && binds[i].SubPath == nil {
			want.hostPath = filepath.Join(want.hostPath, want.subPath)
			want.subPath = ""
		}
		if !binds[i].matchesVolume(want) {
			return nil, checkpoint.ErrMigrationMounts
		}
		binds = slices.Delete(binds, i, i+1)
	}
	return c.agentBinds(binds)
}

func (c *Client) migrationVolumes(bindings *checkpoint.MigrationBindings) ([]volumeMount, error) {
	if bindings == nil {
		return nil, nil
	}
	volumes := make([]volumeMount, 0, len(bindings.Volumes))
	seen := make(map[string]bool)
	for _, v := range bindings.Volumes {
		if err := validateVolumeDTOShape(v); err != nil || seen[v.MountPath] ||
			!filepath.IsAbs(v.MountPath) || strings.ContainsRune(v.MountPath, 0) || slices.Contains(strings.Split(v.MountPath, "/"), "..") {
			return nil, checkpoint.ErrMigrationMounts
		}
		seen[v.MountPath] = true
		root := filepath.Join(getVolumeMountBasePath(), volumeMountPrefix+v.VolumeId)
		if ref := v.Filestore; ref != nil {
			root = filestoreDataDir(filepath.Join(getVolumeMountBasePath(), filestoreMountPrefix+ref.Instance), v.VolumeId)
		} else if bindings.VolumeBackend != c.volumeBackend || (c.volumeBackend != volumeBackendGCS && c.volumeBackend != volumeBackendS3) {
			return nil, checkpoint.ErrMigrationMounts
		}
		mount := volumeMount{hostPath: root, mountPath: v.MountPath, readOnly: v.ReadOnly}
		if v.Subpath != nil {
			mount.subPath = *v.Subpath
		}
		volumes = append(volumes, mount)
	}
	return volumes, nil
}

func (v migrationBind) matchesVolume(want volumeMount) bool {
	cloud := want.readOnly || want.subPath != ""
	return v.Host == want.hostPath && v.ReadOnly == want.readOnly && v.Cloud != nil && *v.Cloud == cloud &&
		(v.Managed != nil) == cloud && (v.Managed == nil || *v.Managed == "") &&
		(v.SubPath != nil) == (want.subPath != "") && (v.SubPath == nil || *v.SubPath == want.subPath)
}

// The API may refresh a Filestore server address for this instance at start.
// All disk-visible bindings must still match the import and the native Box.
func (c *Client) prepareMigratedVolumes(ctx context.Context, req *checkpoint.RestoreRequest, metadata map[string]string) error {
	want, err := c.migrationVolumes(req.Bindings)
	if err != nil {
		return err
	}
	current := *req.Bindings
	current.Volumes = nil
	if json.Unmarshal([]byte(metadata["volumes"]), &current.Volumes) != nil {
		return checkpoint.ErrMigrationMounts
	}
	got, err := c.migrationVolumes(&current)
	if err != nil || !slices.Equal(got, want) {
		return checkpoint.ErrMigrationMounts
	}
	backend := nativeCheckpointRecovery{client: c, target: req.Target, migration: true, bindings: &current,
		requiresAgents: req.Archive.RequiresAgents, restartPin: req.Archive.PinnedImage, restoreKey: req.RestoreKey()}
	_, err = backend.Lookup(ctx, req.Target, "")
	return err
}

func (c *Client) CheckMigrationTarget(ctx context.Context, agents bool, pin string, bindings *checkpoint.MigrationBindings) error {
	if agents {
		if err := c.CheckMigrationAgents(); err != nil {
			return err
		}
	}
	if pin != "" {
		if _, err := checkpoint.PinImage(pin, ""); err != nil {
			return err
		}
		if c == nil || c.runtime == nil {
			return errRuntimeUnavailable
		}
		images, err := c.runtime.Images()
		if err != nil {
			return err
		}
		defer images.Close()
		if err := images.RunnerCheckImage(ctx, pin); err != nil {
			return fmt.Errorf("cannot load pinned restart image: %w", err)
		}
	}
	if bindings == nil {
		return nil
	}
	if _, err := c.migrationVolumes(bindings); err != nil {
		return err
	}
	return c.preflightRecoveryVolumes(ctx, slices.Clone(bindings.Volumes))
}

func (n nativeCheckpointRecovery) migrationOptions(ctx context.Context, artifact checkpoint.Artifact) ([]sdk.BoxOption, error) {
	var pin string
	if artifact.RequiresImage {
		pin = artifact.PinnedImage
	}
	if err := n.client.CheckMigrationTarget(ctx, artifact.RequiresAgents, pin, n.bindings); err != nil {
		return nil, err
	}
	volumes, err := n.client.migrationVolumes(n.bindings)
	if err != nil {
		return nil, err
	}
	var names []string
	if n.bindings != nil {
		names = n.bindings.SecretNames
	}
	if err := validateMigrationSecrets(n.secrets, names); err != nil {
		return nil, err
	}
	var options []sdk.BoxOption
	for _, vol := range volumes {
		options = append(options, bindMountOption(vol))
	}
	for _, secret := range secretSpecs(n.secrets) {
		options = append(options, sdk.WithSecret(secret))
	}
	return options, nil
}

func validateMigrationSecrets(secrets []dto.SecretDTO, names []string) error {
	if len(names) != len(secrets) {
		return fmt.Errorf("missing migration secrets")
	}
	seen := map[string]bool{}
	for i, s := range secrets {
		if s.Name != names[i] || seen[s.Name] || s.Value == "" || s.Name == "" {
			return fmt.Errorf("migration secret binding mismatch")
		}
		seen[s.Name] = true
	}
	return validateRecreatableSecrets(secrets)
}
