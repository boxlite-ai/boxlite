// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
package controllers

import (
	"context"
	"errors"
	"net/http"
	"strings"
	"time"
	"unicode/utf8"

	managed "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/boxlite-ai/runner/pkg/runner"
	"github.com/gin-gonic/gin"
)

const agentPreviewTimeout = 15 * time.Second

func renameAgent(c *gin.Context) {
	var body struct{ Title string }
	c.Request.Body = http.MaxBytesReader(c.Writer, c.Request.Body, 4096)
	err := c.ShouldBindJSON(&body)
	title := strings.TrimSpace(body.Title)
	if err != nil || title == "" || utf8.RuneCountInString(body.Title) > 120 {
		c.Status(http.StatusBadRequest)
		return
	}
	performPreview(c, gin.H{"title": title}, func(ctx context.Context, client *managed.Client) error {
		return client.RenameSession(ctx, c.Param("boxId"), c.Param("agentId"), title)
	})
}

func promoteAgentTurn(c *gin.Context) {
	turn := c.Param("turnId")
	performPreview(c, gin.H{"id": turn, "status": "accepted"}, func(ctx context.Context, client *managed.Client) error {
		return client.PromoteTurn(ctx, c.Param("boxId"), c.Param("agentId"), turn)
	})
}

func removeQueuedAgentTurn(c *gin.Context) {
	turn := c.Param("turnId")
	performPreview(c, gin.H{"id": turn, "status": "removed"}, func(ctx context.Context, client *managed.Client) error {
		return client.RemoveQueuedTurn(ctx, c.Param("boxId"), c.Param("agentId"), turn)
	})
}

// performPreview answers with done once the operation succeeds.
func performPreview(c *gin.Context, done gin.H, operation func(context.Context, *managed.Client) error) {
	ctx, cancel := context.WithTimeout(c.Request.Context(), agentPreviewTimeout)
	defer cancel()
	r, err := runner.GetInstance(nil)
	if err != nil {
		c.Status(http.StatusServiceUnavailable)
		return
	}
	err = operation(ctx, r.Boxlite)
	switch {
	case err == nil:
		c.JSON(http.StatusOK, done)
	case errors.Is(err, managed.ErrInvalidSession):
		c.Status(http.StatusBadRequest)
	case errors.Is(err, managed.ErrNotQueued):
		c.JSON(http.StatusConflict, gin.H{"message": "This message is no longer waiting."})
	case errors.Is(err, managed.ErrBoxNotRunning):
		c.JSON(http.StatusConflict, gin.H{"message": "The Box is not running."})
	default:
		c.JSON(http.StatusBadGateway, gin.H{"message": "Agent operation unavailable. Check the session before retrying."})
	}
}
