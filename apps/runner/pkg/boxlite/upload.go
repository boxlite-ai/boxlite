// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"context"
	"fmt"
	"sync"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
)

// UploadIncarnation is an in-memory lease bound to one live VM handle.
// Its context is canceled when that handle is stopped, evicted, forgotten,
// replaced, or when the runner shuts down.
type UploadIncarnation struct {
	box    *sdk.Box
	live   context.Context
	cancel context.CancelFunc
	commit sync.RWMutex
}

// Context is canceled once this VM incarnation is revoked.
func (i *UploadIncarnation) Context() context.Context { return i.live }

// LockCommit orders session state changes against Runner teardown.
func (i *UploadIncarnation) LockCommit() func() {
	i.commit.RLock()
	return i.commit.RUnlock
}

// PrepareFileUpload resolves the current box handle while serialized with
// checkpoint and lifecycle operations and returns a lease for this VM incarnation.
func (c *Client) PrepareFileUpload(ctx context.Context, boxID string) (*sdk.Box, *UploadIncarnation, error) {
	if err := c.checkUploadAdmissionsOpen(); err != nil {
		return nil, nil, err
	}
	operation, err := c.lockCheckpointTarget(ctx, boxID)
	if err != nil {
		return nil, nil, err
	}
	defer operation.Close()
	if err := c.checkUploadAdmissionsOpen(); err != nil {
		return nil, nil, err
	}
	fetchBox := c.getOrFetchBox
	if c.uploadBoxFetcher != nil {
		fetchBox = c.uploadBoxFetcher
	} else {
		info, err := c.nativeBoxInfo(ctx, boxID)
		if err != nil {
			return nil, nil, err
		}
		if info.State != sdk.StateRunning {
			if info.State != sdk.StatePaused {
				c.mu.Lock()
				c.revokeFileUploadLocked(boxID)
				c.mu.Unlock()
			}
			return nil, nil, &sdk.Error{Code: sdk.ErrStopped, Message: fmt.Sprintf("box %s is %s", boxID, info.State)}
		}
	}
	box, err := fetchBox(ctx, boxID)
	if err != nil {
		return nil, nil, err
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.uploadAdmissionsClosed {
		return nil, nil, &sdk.Error{Code: sdk.ErrStopped, Message: "runner is shutting down"}
	}
	if c.boxes[boxID] != box {
		return nil, nil, &sdk.Error{Code: sdk.ErrStopped, Message: "box changed during upload preparation"}
	}
	if existing, ok := c.uploadIncarnations[boxID]; ok && existing.box == box {
		return box, existing, nil
	}
	c.revokeFileUploadLocked(boxID)
	if c.uploadIncarnations == nil {
		c.uploadIncarnations = make(map[string]*UploadIncarnation)
	}
	live, cancel := context.WithCancel(context.Background())
	incarnation := &UploadIncarnation{box: box, live: live, cancel: cancel}
	c.uploadIncarnations[boxID] = incarnation
	return box, incarnation, nil
}

func (c *Client) checkUploadAdmissionsOpen() error {
	c.mu.RLock()
	closed := c.uploadAdmissionsClosed
	c.mu.RUnlock()
	if closed {
		return &sdk.Error{Code: sdk.ErrStopped, Message: "runner is shutting down"}
	}
	return nil
}

func (c *Client) closeUploadIncarnationsLocked() {
	c.uploadAdmissionsClosed = true
	for boxID := range c.uploadIncarnations {
		c.revokeFileUploadLocked(boxID)
	}
}

func (c *Client) revokeFileUploadLocked(boxID string) {
	if target, ok := c.uploadIncarnations[boxID]; ok {
		target.commit.Lock()
		target.cancel()
		target.commit.Unlock()
		delete(c.uploadIncarnations, boxID)
	}
}
