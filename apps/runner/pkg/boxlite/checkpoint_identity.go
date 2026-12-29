// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"context"
	"fmt"
	"strings"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
)

func (c *Client) nativeBoxID(target string) (string, error) {
	if c.homeDir == "" {
		return target, nil
	}
	return c.checkpointOperations().Resolve(target)
}

// SavedBoxInfo reads the published Box, including edits saved after creation.
func (c *Client) SavedBoxInfo(ctx context.Context, target string) (*sdk.BoxInfo, error) {
	return c.nativeBoxInfo(ctx, target)
}

func (c *Client) nativeBoxInfo(ctx context.Context, target string) (*sdk.BoxInfo, error) {
	id, err := c.nativeBoxID(target)
	if err != nil {
		return nil, err
	}
	if id == "" {
		return nil, &sdk.Error{Code: sdk.ErrNotFound, Message: "checkpoint create has no published Box"}
	}
	info, err := c.runtime.GetInfo(ctx, id)
	if err == nil && id != target {
		if info.ID != id {
			return nil, fmt.Errorf("published checkpoint Box %s resolves to a different native ID", target)
		}
		info.Name = target
	}
	return info, err
}

func (c *Client) publishedBox(ctx context.Context, target string) (*sdk.Box, error) {
	id, err := c.nativeBoxID(target)
	if err != nil {
		return nil, err
	}
	return c.getResolvedBox(ctx, target, id)
}

// The runtime also accepts names. A published ID must match exactly.
func (c *Client) getResolvedBox(ctx context.Context, target, id string) (*sdk.Box, error) {
	if id == "" {
		return nil, &sdk.Error{Code: sdk.ErrNotFound, Message: "checkpoint create has no published Box"}
	}
	bx, err := c.runtime.Get(ctx, id)
	if err == nil && id != target && bx.ID() != id {
		bx.Close()
		return nil, fmt.Errorf("published checkpoint Box %s resolves to a different native ID", target)
	}
	return bx, err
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
		if id != "" {
			byNativeID[id] = target
		}
	}
	visible := boxes[:0]
	for _, info := range boxes {
		if target := byNativeID[info.ID]; target != "" {
			info.Name = target
		} else if _, reserved := bindings[info.Name]; reserved || strings.HasPrefix(info.Name, "checkpoint-") {
			continue
		}
		visible = append(visible, info)
	}
	return visible, nil
}
