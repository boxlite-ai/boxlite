// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package executor

import (
	"context"
	"encoding/json"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	bl "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/boxlite-ai/runner/pkg/checkpoint"
)

// The normal migration legs use the protected lease for a bound Box. The
// archive contains only the disk. The next start obtains the pinned route.
func (e *Executor) migrateProtected(ctx context.Context, work ProxyWork, runtime *bl.Client,
	grant func(context.Context, string) (bl.ProtectedBootAdmission, error), claim *ProxyClaim,
) (ProxyBootResult, error) {
	var empty ProxyBootResult
	var cmd struct {
		Type      string                        `json:"type"`
		Reference checkpoint.Reference          `json:"reference"`
		Source    *bl.ProtectedCheckpointSource `json:"source,omitempty"`
		Restore   *checkpoint.RestoreRequest    `json:"restore,omitempty"`
		Key       *bootIdentity                 `json:"key,omitempty"`
	}
	if work.decode(&cmd) != nil || cmd.Reference.SourceBoxID != work.BoxID || cmd.Reference.Kind != checkpoint.KindDisk {
		return empty, errProxyWork
	}
	files, err := e.checkpointSetup(cmd.Reference.ArcPath)
	if err != nil {
		return empty, err
	}
	result := ProxyBootResult{BoxID: work.BoxID}
	switch cmd.Type {
	case "EXPORT_BOX":
		source := cmd.Source
		if source == nil || source.BoxID != work.BoxID || source.RunnerID != work.RunnerID {
			return empty, errProxyWork
		}
		authorized := false
		authorize := func(ctx context.Context) error {
			admission, err := grant(ctx, source.NativeID)
			if err != nil || admission.NativeID != source.NativeID {
				return errProxyWork
			}
			authorized = true
			return nil
		}
		archive, err := files.Export(ctx, cmd.Reference, func(ctx context.Context, dir string) (checkpoint.CaptureResult, error) {
			return runtime.ExportProtectedMigration(ctx, *source, dir, authorize)
		})
		if err != nil {
			return empty, err
		}
		// A cached export skips the capture callback.
		if !authorized && authorize(ctx) != nil {
			return empty, errProxyWork
		}
		if _, err := files.Upload(ctx, archive, e.archiveStore); err != nil {
			return empty, err
		}
		result.NativeID = source.NativeID
		result.Receipt, err = json.Marshal(archive)
		return result, err
	case "IMPORT_BOX":
		if cmd.Restore == nil || cmd.Restore.Target != work.BoxID || cmd.Restore.Archive.Reference != cmd.Reference {
			return empty, errProxyWork
		}
		prep := bl.ProtectedPreparation{AttemptID: cmd.Reference.CheckpointID, Fingerprint: claim.Fingerprint,
			Authorize: func(ctx context.Context) error {
				_, err := grant(ctx, "")
				claim.Recheck = true
				return err
			}}
		result.NativeID, err = runtime.ImportProtectedMigration(ctx, *cmd.Restore, prep, files, e.archiveStore)
		return result, err
	case "ROLLBACK_EXPORT_BOX":
		if _, err := grant(ctx, ""); err != nil {
			return empty, err
		}
	case "DISCARD_EXPORTED_BOX", "ROLLBACK_IMPORT_BOX":
		if cmd.Key == nil || !cmd.Key.matches(work.RunnerID) ||
			(cmd.Type == "ROLLBACK_IMPORT_BOX" && cmd.Key.AttemptID != cmd.Reference.CheckpointID) {
			return empty, errProxyWork
		}
		result.Receipt, err = runtime.AuthorizedProtectedBoot(ctx, work.BoxID, cmd.Key.AttemptID, sdk.ProtectedBootRetire, *cmd.Key, grant)
		if err != nil || cmd.Type == "ROLLBACK_IMPORT_BOX" {
			return result, err
		}
	default:
		return empty, errProxyWork
	}
	return result, files.DiscardMigration(ctx, cmd.Reference, e.archiveStore)
}
