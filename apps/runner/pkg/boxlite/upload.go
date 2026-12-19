// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"context"
	"fmt"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
)

type uploadCancel struct {
	nativeID string
	ctx      context.Context
	cancel   context.CancelFunc
}

// PrepareFileUpload resolves the current box handle while serialized with
// checkpoint and lifecycle operations and returns a per-box upload context.
func (c *Client) PrepareFileUpload(ctx context.Context, boxID string) (*sdk.Box, context.Context, error) {
	if err := c.checkAdmissionsOpen(); err != nil {
		return nil, nil, err
	}
	operation, err := c.lockCheckpointTarget(ctx, boxID)
	if err != nil {
		return nil, nil, err
	}
	defer operation.Close()
	if err := c.checkAdmissionsOpen(); err != nil {
		return nil, nil, err
	}
	var nativeID string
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
				c.cancelFileUploadsLocked(boxID)
				c.mu.Unlock()
			}
			return nil, nil, &sdk.Error{Code: sdk.ErrStopped, Message: fmt.Sprintf("box %s is %s", boxID, info.State)}
		}
		nativeID = info.ID
	}
	box, err := fetchBox(ctx, boxID)
	if err != nil {
		return nil, nil, err
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.admissionsClosed {
		return nil, nil, &sdk.Error{Code: sdk.ErrStopped, Message: "runner is shutting down"}
	}
	if existing := c.uploadCancels[boxID]; existing != nil && existing.ctx.Err() == nil {
		if existing.nativeID == "" && nativeID != "" {
			existing.nativeID = nativeID
		}
		return box, existing.ctx, nil
	}
	if c.uploadCancels == nil {
		c.uploadCancels = make(map[string]*uploadCancel)
	}
	live, cancel := context.WithCancel(context.Background())
	c.uploadCancels[boxID] = &uploadCancel{
		nativeID: nativeID,
		ctx:      live,
		cancel:   cancel,
	}
	return box, live, nil
}

func (c *Client) checkAdmissionsOpen() error {
	c.mu.RLock()
	closed := c.admissionsClosed
	c.mu.RUnlock()
	if closed {
		return &sdk.Error{Code: sdk.ErrStopped, Message: "runner is shutting down"}
	}
	return nil
}

func (c *Client) sealAdmissionsLocked() {
	c.admissionsClosed = true
	if c.stopWatch != nil {
		c.stopWatch()
	}
	for boxID := range c.uploadCancels {
		c.cancelFileUploadsLocked(boxID)
	}
}

func (c *Client) cancelFileUploadsLocked(boxID string) {
	if entry, ok := c.uploadCancels[boxID]; ok {
		entry.cancel()
		delete(c.uploadCancels, boxID)
	}
}
