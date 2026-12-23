// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
package controllers

import (
	"context"
	"errors"
	managed "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/boxlite-ai/runner/pkg/runner"
	"github.com/gin-gonic/gin"
	"time"
)

func agentPreview(c *gin.Context) {
	ctx, cancel := context.WithTimeout(c.Request.Context(), 15*time.Second)
	defer cancel()
	r, err := runner.GetInstance(nil)
	if err != nil {
		c.Status(503)
		return
	}
	data, err := r.Boxlite.OpenCodePreview(ctx, c.Param("boxId"), c.Param("agentId"), c.Param("turnId"))
	switch {
	case errors.Is(err, managed.ErrNotQueued), errors.Is(err, managed.ErrBoxNotRunning):
		c.JSON(409, gin.H{"message": "The Box must be running and the selected message still queued."})
	case err != nil:
		c.JSON(502, gin.H{"message": "OpenCode did not return a usable response. Check the session before retrying."})
	default:
		c.JSON(200, data)
	}
}
