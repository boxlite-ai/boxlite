// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package checkpoint

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strings"

	"github.com/google/uuid"
)

const ProtectedAllocationPrefix = "protected-allocation-"

// ProtectedAllocation records the native instance independent of its boot attempts.
type ProtectedAllocation struct {
	BoxID        string `json:"box_id"`
	AttemptID    string `json:"attempt_id"`
	NativeID     string `json:"native_id,omitempty"`
	Fingerprint  string `json:"fingerprint,omitempty"`
	CreatorPID   int    `json:"creator_pid"`
	InFlight     bool   `json:"in_flight,omitempty"`
	BootAttempt  string `json:"boot_attempt,omitempty"`
	Booted       bool   `json:"booted,omitempty"`
	Direct       bool   `json:"settled_direct,omitempty"`
	ExistingName string `json:"existing_name,omitempty"`
}

func (a ProtectedAllocation) UnstartedMigration() bool {
	return !a.Booted && !a.InFlight && a.NativeID != "" && a.BootAttempt == "" && strings.HasPrefix(a.Fingerprint, "migration:disk:")
}

func (a ProtectedAllocation) NativeName() string {
	if a.ExistingName != "" {
		return a.ExistingName
	}
	digest := sha256.Sum256([]byte(a.BoxID + "\x00" + a.AttemptID))
	return ProtectedAllocationPrefix + hex.EncodeToString(digest[:16])
}

func (a ProtectedAllocation) NativeMarker() string {
	if a.ExistingName != "" {
		return ""
	}
	return a.AttemptID
}

func (a ProtectedAllocation) validExistingName() bool {
	return a.ExistingName == "" || (a.NativeID != "" && filepath.IsLocal(a.ExistingName) &&
		filepath.Base(a.ExistingName) == a.ExistingName && !strings.HasPrefix(a.ExistingName, ProtectedAllocationPrefix) &&
		!strings.ContainsRune(a.ExistingName, 0))
}

func validAllocationAttempt(attempt string) bool {
	id, err := uuid.Parse(attempt)
	return err == nil && id != uuid.Nil && id.String() == attempt
}

func allocationDirectory(targetPath string) string {
	return strings.TrimSuffix(targetPath, ".json") + ".allocations"
}

func (l *TargetLease) ProtectedAllocation() (*ProtectedAllocation, error) {
	return readProtectedAllocation(filepath.Join(allocationDirectory(l.path), "current"), l.target)
}

func (o Operations) ProtectedAllocation(target string) (*ProtectedAllocation, error) {
	digest := sha256.Sum256([]byte(target))
	dir := filepath.Join(o.Root, hex.EncodeToString(digest[:])+".allocations")
	return readProtectedAllocation(filepath.Join(dir, "current"), target)
}

func (o Operations) ProtectedAllocationBindings() (map[string]string, error) {
	paths, err := filepath.Glob(filepath.Join(o.Root, "*.allocations", "current"))
	if err != nil {
		return nil, err
	}
	bindings := make(map[string]string)
	for _, path := range paths {
		record, err := readProtectedAllocation(path, "")
		if err != nil {
			return nil, err
		}
		if record != nil && record.NativeID != "" {
			bindings[record.BoxID] = record.NativeID
		}
	}
	return bindings, nil
}

func (a ProtectedAllocation) valid() bool {
	return a.BoxID != "" && validAllocationAttempt(a.AttemptID) && a.CreatorPID >= 2 &&
		a.validExistingName() && (a.BootAttempt == "" || validAllocationAttempt(a.BootAttempt)) &&
		(!a.Booted || (a.BootAttempt != "" && a.NativeID != ""))
}

func (l *TargetLease) SaveProtectedAllocation(record ProtectedAllocation) error {
	if record.BoxID != l.target || !record.valid() {
		return fmt.Errorf("invalid protected allocation owner")
	}
	dir := allocationDirectory(l.path)
	if err := ensureAllocationDirectory(dir); err != nil {
		return err
	}
	return writeOperationRecord(filepath.Join(dir, "current"), record)
}

// CloseProtectedAllocation is durable before any removal. A delayed allocate
// can never reuse the same attempt, including after a different attempt starts.
func (l *TargetLease) CloseProtectedAllocation(attempt string) error {
	if closed, err := l.ProtectedAllocationClosed(attempt); err != nil || closed {
		return err
	}
	owner, err := l.ProtectedAllocation()
	if err != nil {
		return err
	}
	dir := allocationDirectory(l.path)
	if err := ensureAllocationDirectory(dir); err != nil {
		return err
	}
	path := filepath.Join(dir, attempt+".closed")
	if owner != nil && owner.AttemptID == attempt && owner.NativeID != "" {
		return writeOperationRecord(path, owner.NativeID)
	}
	return writeOperationRecord(path, true)
}

func (l *TargetLease) ProtectedAllocationClosed(attempt string) (bool, error) {
	_, closed, err := l.ClosedAllocationIdentity(attempt)
	return closed, err
}

// ClosedAllocationIdentity survives a crash between clearing the owner and
// saving the retirement receipt. A bare true means no native ID was recorded.
func (l *TargetLease) ClosedAllocationIdentity(attempt string) (string, bool, error) {
	if !validAllocationAttempt(attempt) {
		return "", false, fmt.Errorf("invalid protected allocation attempt")
	}
	file, err := regularFile(filepath.Join(allocationDirectory(l.path), attempt+".closed"))
	if errors.Is(err, os.ErrNotExist) {
		return "", false, nil
	}
	if err != nil {
		return "", false, err
	}
	defer file.Close()
	contents, err := io.ReadAll(io.LimitReader(file, maxOperationRecordSize+1))
	if err != nil {
		return "", false, err
	}
	if string(contents) == "true" {
		return "", true, nil
	}
	var id string
	if len(contents) > maxOperationRecordSize || json.Unmarshal(contents, &id) != nil || id == "" {
		return "", false, fmt.Errorf("invalid closed protected allocation record")
	}
	return id, true, nil
}

func (l *TargetLease) ClearProtectedAllocation() error {
	dir := allocationDirectory(l.path)
	if err := os.Remove(filepath.Join(dir, "current")); err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return nil
		}
		return err
	}
	return syncDirectory(dir)
}

func ensureAllocationDirectory(dir string) error {
	if err := os.Mkdir(dir, 0700); err != nil && !errors.Is(err, os.ErrExist) {
		return err
	}
	if err := privateDirectory(dir); err != nil {
		return err
	}
	return syncDirectory(filepath.Dir(dir))
}

// ProtectedRetirement survives deletion of the native Box and its Runtime row.
type ProtectedRetirement struct {
	NativeID string          `json:"native_id"`
	Receipt  json.RawMessage `json:"receipt"`
	Complete bool            `json:"complete"`
}

func (l *TargetLease) ProtectedRetirement(attempt string) (*ProtectedRetirement, error) {
	if !validAllocationAttempt(attempt) {
		return nil, fmt.Errorf("invalid protected allocation attempt")
	}
	file, err := regularFile(filepath.Join(allocationDirectory(l.path), attempt+".retirement"))
	if errors.Is(err, os.ErrNotExist) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	defer file.Close()
	document, err := io.ReadAll(io.LimitReader(file, maxOperationRecordSize+1))
	if err != nil {
		return nil, err
	}
	var proof ProtectedRetirement
	if len(document) > maxOperationRecordSize || json.Unmarshal(document, &proof) != nil || len(proof.Receipt) == 0 {
		return nil, fmt.Errorf("invalid protected retirement proof")
	}
	return &proof, nil
}

func (l *TargetLease) SaveProtectedRetirement(attempt string, proof ProtectedRetirement) error {
	if !validAllocationAttempt(attempt) || len(proof.Receipt) == 0 {
		return fmt.Errorf("invalid protected retirement proof")
	}
	dir := allocationDirectory(l.path)
	if err := ensureAllocationDirectory(dir); err != nil {
		return err
	}
	return writeOperationRecord(filepath.Join(dir, attempt+".retirement"), proof)
}

func readProtectedAllocation(path, target string) (*ProtectedAllocation, error) {
	file, err := regularFile(path)
	if errors.Is(err, os.ErrNotExist) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	defer file.Close()
	document, err := io.ReadAll(io.LimitReader(file, maxOperationRecordSize+1))
	if err != nil {
		return nil, err
	}
	var record ProtectedAllocation
	if len(document) > maxOperationRecordSize || json.Unmarshal(document, &record) != nil ||
		(target != "" && record.BoxID != target) || !record.valid() {
		return nil, fmt.Errorf("invalid protected allocation record")
	}
	return &record, nil
}
