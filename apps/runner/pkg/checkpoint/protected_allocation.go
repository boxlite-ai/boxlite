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
	ExistingName string `json:"existing_name,omitempty"`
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

func (l *TargetLease) SaveProtectedAllocation(record ProtectedAllocation) error {
	if record.BoxID != l.target || !validAllocationAttempt(record.AttemptID) || record.CreatorPID < 2 ||
		!record.validExistingName() {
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
	if !validAllocationAttempt(attempt) {
		return fmt.Errorf("invalid protected allocation attempt")
	}
	dir := allocationDirectory(l.path)
	if err := ensureAllocationDirectory(dir); err != nil {
		return err
	}
	return writeOperationRecord(filepath.Join(dir, attempt+".closed"), true)
}

func (l *TargetLease) ProtectedAllocationClosed(attempt string) (bool, error) {
	if !validAllocationAttempt(attempt) {
		return false, fmt.Errorf("invalid protected allocation attempt")
	}
	file, err := regularFile(filepath.Join(allocationDirectory(l.path), attempt+".closed"))
	if errors.Is(err, os.ErrNotExist) {
		return false, nil
	}
	if err != nil {
		return false, err
	}
	defer file.Close()
	contents, err := io.ReadAll(io.LimitReader(file, 5))
	if err != nil {
		return false, err
	}
	if string(contents) != "true" {
		return false, fmt.Errorf("invalid closed protected allocation record")
	}
	return true, nil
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
	document, err := io.ReadAll(io.LimitReader(file, 64*1024+1))
	if err != nil {
		return nil, err
	}
	var proof ProtectedRetirement
	if len(document) > 64*1024 || json.Unmarshal(document, &proof) != nil || len(proof.Receipt) == 0 {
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
	document, err := io.ReadAll(io.LimitReader(file, 4097))
	if err != nil {
		return nil, err
	}
	var record ProtectedAllocation
	if len(document) > 4096 || json.Unmarshal(document, &record) != nil || record.BoxID == "" ||
		(target != "" && record.BoxID != target) || !validAllocationAttempt(record.AttemptID) || record.CreatorPID < 2 ||
		!record.validExistingName() ||
		(record.BootAttempt != "" && !validAllocationAttempt(record.BootAttempt)) ||
		(record.Booted && (record.BootAttempt == "" || record.NativeID == "")) {
		return nil, fmt.Errorf("invalid protected allocation record")
	}
	return &record, nil
}
