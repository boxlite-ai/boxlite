// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package checkpoint

import (
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"

	"github.com/google/uuid"
)

// ProxyBoot ties cleanup to a native allocation, even if the same public
// Box ID has since moved. No route or credential is written to this record.
type ProxyBoot struct {
	Box     string `json:"box_id"`
	Runner  string `json:"runner_id"`
	Epoch   string `json:"epoch"`
	Attempt string `json:"attempt"`
	Native  string `json:"native_id"`
}

type proxyRecord struct {
	Owner ProxyBoot `json:"owner"`
	State string    `json:"state"`
}

var ErrProxyOwner = errors.New("proxy boot ownership changed")

func (l *TargetLease) proxyPath(owner ProxyBoot) (string, error) {
	if l.file == nil || l.target != owner.Box || owner.Native == "" || len(owner.Native) > 128 || owner.Runner == "" {
		return "", ErrProxyOwner
	}
	for _, value := range []string{owner.Attempt, owner.Epoch} {
		id, err := uuid.Parse(value)
		if err != nil || id == uuid.Nil || id.String() != value {
			return "", ErrProxyOwner
		}
	}
	return l.path + ".boot", nil
}

func (l *TargetLease) proxyState(owner ProxyBoot) (string, string, error) {
	path, err := l.proxyPath(owner)
	if err != nil {
		return "", "", err
	}
	f, err := regularFile(path)
	if errors.Is(err, os.ErrNotExist) {
		return path, "", nil
	}
	if err != nil {
		return "", "", err
	}
	defer f.Close()
	var r proxyRecord
	data, err := io.ReadAll(io.LimitReader(f, 4097))
	if err != nil || len(data) > 4096 || json.Unmarshal(data, &r) != nil || r.State == "" {
		return "", "", ErrProxyOwner
	}
	if r.Owner != owner {
		if r.Owner.Box == owner.Box && (r.State == "retired" || r.State == "started") && r.Owner.Attempt != owner.Attempt && r.Owner.Epoch != owner.Epoch {
			return path, "", nil
		}
		return "", "", ErrProxyOwner
	}
	return path, r.State, nil
}

// Call only after validating the grant and resolving the exact native Box
// under this lease. Terminal attempts cannot be booted again.
func (l *TargetLease) ClaimProxyBoot(owner ProxyBoot) error {
	path, state, err := l.proxyState(owner)
	if err != nil {
		return err
	}
	switch state {
	case "":
		return writeOperationRecord(path, proxyRecord{owner, "claimed"})
	case "claimed":
		return nil
	default:
		return ErrProxyOwner
	}
}

// A timely opening receipt has committed on the primary. This owner can
// no longer authorize failed-boot cleanup, including after a restart.
func (l *TargetLease) CommitProxyBoot(owner ProxyBoot) error {
	path, state, err := l.proxyState(owner)
	if err != nil {
		return err
	}
	if state == "started" {
		return nil
	}
	if state != "claimed" {
		return ErrProxyOwner
	}
	return writeOperationRecord(path, proxyRecord{owner, "started"})
}

// Hold the existing target lease through both operations. The callback
// verifies the current native identity before any removal. A failed volume
// cleanup resumes from that step, without deleting the Box a second time.
func (l *TargetLease) RetireProxyBoot(owner ProxyBoot, remove func(string) error, volumes func() error) error {
	path, state, err := l.proxyState(owner)
	if err != nil {
		return err
	}
	switch state {
	case "retired":
		return nil
	case "claimed":
		if err := writeOperationRecord(path, proxyRecord{owner, "removing"}); err != nil {
			return err
		}
		fallthrough
	case "removing":
		if err := remove(owner.Native); err != nil {
			return err
		}
		if err := writeOperationRecord(path, proxyRecord{owner, "volumes"}); err != nil {
			return err
		}
		fallthrough
	case "volumes":
		if err := volumes(); err != nil {
			return err
		}
		return writeOperationRecord(path, proxyRecord{owner, "retired"})
	default:
		return fmt.Errorf("%w: no matching cleanup record", ErrProxyOwner)
	}
}
