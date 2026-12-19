// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"context"
	"strings"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
)

func (c *Client) nativeBoxID(target string) (string, error) {
	if c.homeDir == "" {
		return target, nil
	}
	return c.checkpointOperations().Resolve(target)
}

func (c *Client) nativeBoxInfo(ctx context.Context, target string) (*sdk.BoxInfo, error) {
	id, err := c.nativeBoxID(target)
	if err != nil {
		return nil, err
	}
	return c.resolvedBoxInfo(ctx, id, target)
}

func (c *Client) resolvedBoxInfo(ctx context.Context, id, target string) (*sdk.BoxInfo, error) {
	info, err := c.runtime.GetInfo(ctx, id)
	if err == nil && id != target {
		info.Name = target
	}
	return info, err
}

// SavedBoxInfo reads the published target, including policy edits saved after creation.
func (c *Client) SavedBoxInfo(ctx context.Context, target string) (*sdk.BoxInfo, error) {
	id, err := c.nativeBoxID(target)
	if err != nil {
		return nil, err
	}
	c.mu.RLock()
	defer c.mu.RUnlock()
	if c.uploadAdmissionsClosed {
		return nil, &sdk.Error{Code: sdk.ErrStopped, Message: "runner is shutting down"}
	}
	return c.resolvedBoxInfo(context.WithoutCancel(ctx), id, target)
}

func (c *Client) listPublicBoxes(ctx context.Context) ([]sdk.BoxInfo, error) {
	boxes, err := c.runtime.ListInfo(ctx)
	if err != nil || c.homeDir == "" {
		return boxes, err
	}
	bindings, err := c.checkpointOperations().Bindings()
	if err != nil {
		return nil, err
	}
	byNativeID := make(map[string]string, len(bindings))
	for target, id := range bindings {
		byNativeID[id] = target
	}
	visible := boxes[:0]
	for _, info := range boxes {
		if target := byNativeID[info.ID]; target != "" {
			info.Name = target
		} else if strings.HasPrefix(info.Name, "checkpoint-") || bindings[info.Name] != "" {
			continue
		}
		visible = append(visible, info)
	}
	return visible, nil
}
