// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package checkpoint

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strings"
	"time"

	"github.com/containerd/errdefs"
	"golang.org/x/sys/unix"
)

// Operations coordinates checkpoint replacement with ordinary runner lifecycle
// calls. Its key is the public box ID, which survives native ID replacement.
// Lock files remain in place: deleting one could give waiters different inodes.
type Operations struct{ Root string }

type TargetLease struct {
	file   *os.File
	path   string
	target string
}

func targetKey(target string) string {
	digest := sha256.Sum256([]byte(target))
	return hex.EncodeToString(digest[:])
}

func (o Operations) Lock(ctx context.Context, target string) (*TargetLease, error) {
	if o.Root == "" {
		return nil, fmt.Errorf("checkpoint operation requires a work directory")
	}
	if target == "" || len(target) > 128 || strings.ContainsRune(target, 0) {
		return nil, errdefs.ErrInvalidArgument.WithMessage("checkpoint operation requires a valid target")
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if err := os.MkdirAll(o.Root, 0700); err != nil {
		return nil, err
	}
	if err := privateDirectory(o.Root); err != nil {
		return nil, err
	}
	key := targetKey(target)
	file, err := os.OpenFile(filepath.Join(o.Root, key+".lock"), os.O_CREATE|os.O_RDWR|unix.O_NOFOLLOW|unix.O_NONBLOCK, 0600)
	if err != nil {
		return nil, err
	}
	info, err := file.Stat()
	if err != nil || !info.Mode().IsRegular() {
		file.Close()
		return nil, fmt.Errorf("checkpoint target lock must be a regular file")
	}
	for {
		if err := ctx.Err(); err != nil {
			file.Close()
			return nil, err
		}
		err := unix.Flock(int(file.Fd()), unix.LOCK_EX|unix.LOCK_NB)
		if err == nil {
			return &TargetLease{file: file, path: filepath.Join(o.Root, key+".json"), target: target}, nil
		}
		if !errors.Is(err, unix.EWOULDBLOCK) && !errors.Is(err, unix.EAGAIN) {
			file.Close()
			return nil, err
		}
		select {
		case <-ctx.Done():
			file.Close()
			return nil, ctx.Err()
		case <-time.After(20 * time.Millisecond):
		}
	}
}

func (l *TargetLease) Close() error {
	if l.file == nil {
		return nil
	}
	err := unix.Flock(int(l.file.Fd()), unix.LOCK_UN)
	err = errors.Join(err, l.file.Close())
	l.file = nil
	return err
}

// CheckIdle keeps predecessor cleanup serialized with ordinary lifecycle calls.
// An import failure leaves its old target available while a retry is pending.
func (l *TargetLease) CheckIdle() error {
	record, err := l.read()
	if err != nil {
		return err
	}
	if record != nil && record.Stage != "preparing" && record.Stage != "importing" && record.Stage != "accepted" && record.Stage != "invalidated" {
		return errdefs.ErrConflict.WithMessage(fmt.Sprintf("box has unfinished checkpoint operation %s at %s", record.Request.OperationID, record.Stage))
	}
	return nil
}

// Invalidate fences delayed checkpoint deliveries before explicit create or
// destroy has an effect. It leaves a tombstone rather than erasing the sequence.
func (l *TargetLease) Invalidate() error {
	record, err := l.read()
	if err != nil || record == nil {
		return err
	}
	record.Stage = "invalidated"
	return l.write(*record)
}

// Retire fences even a create job that has never reached this runner. Public
// Box IDs are not reused after deletion; migration cleanup uses Invalidate.
func (l *TargetLease) Retire() error {
	record, err := l.read()
	if err != nil {
		return err
	}
	if record == nil {
		record = &restoreRecord{Version: 1, Request: RestoreRequest{Target: l.target}}
	}
	record.Stage, record.Retired = "invalidated", true
	return l.write(*record)
}

type restoreRecord struct {
	Retired       bool              `json:"retired,omitempty"`
	Version       int               `json:"version"`
	Request       RestoreRequest    `json:"request"`
	Stage         string            `json:"stage"`
	PredecessorID string            `json:"predecessorId,omitempty"`
	AcceptedID    string            `json:"acceptedId,omitempty"`
	PublishedID   string            `json:"publishedId,omitempty"`
	RollbackIDs   map[string]string `json:"rollbackIds,omitempty"`
}

// Resolve reads one atomically published journal without reacquiring a target
// lease; lifecycle callers may already hold it. An absent journal uses the
// original native name, so boxes created before checkpoints remain unchanged.
func (o Operations) Resolve(target string) (string, error) {
	lease := TargetLease{path: filepath.Join(o.Root, targetKey(target)+".json"), target: target}
	record, err := lease.read()
	if err != nil {
		return "", err
	}
	if record != nil {
		if record.PublishedID != "" {
			return record.PublishedID, nil
		}
		// An interrupted create has no predecessor. An invalidated record
		// must not release the public name to an unrelated native Box.
		if record.Request.OperationID != "" && (record.Request.Mode == "create" || record.Stage == "invalidated") {
			return record.PredecessorID, nil
		}
	}
	return target, nil
}

// Bindings maps public names to native IDs. An empty ID reserves a name
// without exposing a disk through ListInfo or BoxSync.
func (o Operations) Bindings() (map[string]string, error) {
	// A failed directory listing must not look like an empty inventory
	// when the Runner decides which public volume references to prune.
	entries, err := os.ReadDir(o.Root)
	if err != nil && !os.IsNotExist(err) {
		return nil, err
	}
	bindings := make(map[string]string)
	for _, entry := range entries {
		if !strings.HasSuffix(entry.Name(), ".json") {
			continue
		}
		data, err := os.ReadFile(filepath.Join(o.Root, entry.Name()))
		if err != nil {
			return nil, err
		}
		var record restoreRecord
		if err := json.Unmarshal(data, &record); err != nil {
			return nil, err
		}
		if record.Request.Target == "" || entry.Name() != targetKey(record.Request.Target)+".json" {
			return nil, fmt.Errorf("checkpoint operation target does not match its journal")
		}
		id, err := o.Resolve(record.Request.Target)
		if err != nil {
			return nil, err
		}
		if id != record.Request.Target {
			bindings[record.Request.Target] = id
		}
	}
	return bindings, nil
}

// An unpublished create has no claim on a Box using the public name.
// Unpublished imports require a separate ownership check.
func (l *TargetLease) NativeTargets() ([]string, error) {
	record, err := l.read()
	if err != nil {
		return nil, err
	}
	var ids []string
	if record != nil {
		if record.PublishedID != "" {
			ids = append(ids, record.PublishedID)
		}
		if record.PredecessorID != "" && record.PredecessorID != record.PublishedID {
			ids = append(ids, record.PredecessorID)
		}
	}
	if len(ids) == 0 && (record == nil || record.Request.OperationID == "") {
		ids = append(ids, l.target)
	}
	return ids, nil
}

// CancelMigration binds cleanup to a native ID in the same journal write
// that fences late imports. Only an interrupted import can own a name
// without an accepted ID.
func (l *TargetLease) CancelMigration(req RestoreRequest, lookup func() (string, error)) (string, error) {
	if err := req.validate(); err != nil {
		return "", err
	}
	if req.Target != l.target || req.Mode != "create" || req.OperationID != req.Archive.CheckpointID {
		return "", fmt.Errorf("invalid migration cancellation")
	}
	record, err := l.read()
	if err != nil {
		return "", err
	}
	key := fmt.Sprintf("%s/%d", req.OperationID, req.Sequence)
	if record != nil {
		// A newer operation may have replaced the active request between retries.
		if id := record.RollbackIDs[key]; id != "" {
			return id, nil
		}
		if record.Retired || record.Request.Sequence > req.Sequence {
			return "", nil
		}
		sameSequence := record.Request.Sequence == req.Sequence
		sameOperation := record.Request.OperationID == req.OperationID
		if sameSequence != sameOperation {
			return "", fmt.Errorf("conflicting migration sequence")
		}
	}
	if record == nil || record.Request.Sequence < req.Sequence {
		fence := restoreRecord{Version: 1, Request: req, Stage: "invalidated"}
		if record != nil {
			fence.PublishedID = record.PublishedID
			fence.RollbackIDs = record.RollbackIDs
		}
		return "", l.write(fence)
	}
	id := record.AcceptedID
	if id == "" && record.Stage == "importing" {
		id, err = lookup()
		if err != nil {
			return "", err
		}
	}
	if id != "" {
		if record.RollbackIDs == nil {
			record.RollbackIDs = make(map[string]string)
		}
		record.RollbackIDs[key] = id
	}
	record.Stage = "invalidated"
	return id, l.write(*record)
}

func (l *TargetLease) FinishMigrationRollback(req RestoreRequest) error {
	record, err := l.read()
	if err != nil || record == nil {
		return err
	}
	delete(record.RollbackIDs, fmt.Sprintf("%s/%d", req.OperationID, req.Sequence))
	return l.write(*record)
}

// PublishedMigration returns the inputs of the exact disk accepted by this
// operation. Replacements must never inherit an earlier Box's bindings.
func (l *TargetLease) PublishedMigration() (*RestoreRequest, error) {
	record, err := l.read()
	if err != nil || record == nil || record.Stage != "accepted" ||
		record.PublishedID == "" || record.PublishedID != record.AcceptedID || record.Request.Archive.SourceNativeID == "" {
		return nil, err
	}
	return &record.Request, nil
}

// ReturnKey separates a replacement create or import from the checkpoint it supersedes.
func (l *TargetLease) ReturnKey() (string, error) {
	record, err := l.read()
	if err != nil || record == nil || record.Request.OperationID == "" {
		return "", err
	}
	return "return/" + record.Request.RestoreKey(), nil
}

// PublishReplacement records the exact Box committed by an ordinary create or import.
func (l *TargetLease) PublishReplacement(id string) error {
	if id == "" {
		return fmt.Errorf("empty replacement native ID")
	}
	record, err := l.read()
	if err != nil || record == nil {
		return err
	}
	record.PublishedID, record.PredecessorID = id, ""
	record.Stage = "invalidated"
	return l.write(*record)
}

func (l *TargetLease) ClearPublished() error {
	record, err := l.read()
	if err != nil || record == nil || (record.PublishedID == "" && record.PredecessorID == "") {
		return err
	}
	record.PublishedID, record.PredecessorID = "", ""
	return l.write(*record)
}

// Retirement and invalidation fence replay but retain the cleanup identity.
func (l *TargetLease) UnpublishedCandidate() (*RestoreRequest, error) {
	record, err := l.read()
	if err != nil || record == nil || record.AcceptedID != "" || record.Request.OperationID == "" {
		return nil, err
	}
	return &record.Request, nil
}

func (l *TargetLease) read() (*restoreRecord, error) {
	file, err := regularFile(l.path)
	if errors.Is(err, os.ErrNotExist) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	defer file.Close()
	data, err := io.ReadAll(io.LimitReader(file, 64*1024+1))
	if err != nil {
		return nil, err
	}
	if len(data) > 64*1024 {
		return nil, fmt.Errorf("checkpoint operation record exceeds 64 KiB")
	}
	var record restoreRecord
	if err := json.Unmarshal(data, &record); err != nil {
		return nil, err
	}
	if record.Retired {
		if record.Version != 1 || record.Stage != "invalidated" || record.Request.Target != l.target {
			return nil, fmt.Errorf("invalid retired checkpoint target")
		}
		return &record, nil
	}
	if err := record.Request.validate(); err != nil {
		return nil, err
	}
	switch record.Stage {
	case "preparing", "removing", "importing", "accepted", "invalidated":
	default:
		return nil, fmt.Errorf("unknown checkpoint operation stage %q", record.Stage)
	}
	if record.Version != 1 || record.Request.Target != l.target || (record.Stage == "accepted" && record.AcceptedID == "") {
		return nil, fmt.Errorf("invalid checkpoint operation record")
	}
	return &record, nil
}

func (l *TargetLease) write(record restoreRecord) error {
	return writeOperationRecord(l.path, record)
}

func writeOperationRecord(path string, record any) error {
	data, err := json.Marshal(record)
	if err != nil {
		return err
	}
	if len(data) > 64*1024 {
		return fmt.Errorf("checkpoint operation record exceeds 64 KiB")
	}
	file, err := os.CreateTemp(filepath.Dir(path), ".operation-")
	if err != nil {
		return err
	}
	defer os.Remove(file.Name())
	_, err = file.Write(data)
	if err == nil {
		err = file.Sync()
	}
	err = errors.Join(err, file.Close())
	if err != nil {
		return err
	}
	if err := os.Rename(file.Name(), path); err != nil {
		return err
	}
	return syncDirectory(filepath.Dir(path))
}
