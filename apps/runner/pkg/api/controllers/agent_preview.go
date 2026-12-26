// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
package controllers

import (
	"context"
	"errors"
	"fmt"
	"net/http"
	"runtime"
	"strconv"
	"strings"
	"time"
	"unicode/utf8"

	managed "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/boxlite-ai/runner/pkg/runner"
	"github.com/gin-gonic/gin"
)

func agentPreview(c *gin.Context) {
	ctx, cancel := context.WithTimeout(c.Request.Context(), 15*time.Second)
	defer cancel()
	c.Request = c.Request.WithContext(ctx)
	q := managed.HistoryQuery{Limit: 20}
	status := strings.HasSuffix(c.FullPath(), "/status")
	switch {
	case status:
		q.Limit = 1
		q.StatusOnly = true
	case c.Request.Method == http.MethodPatch:
		var body struct{ Title string }
		c.Request.Body = http.MaxBytesReader(c.Writer, c.Request.Body, 4096)
		if c.ShouldBindJSON(&body) != nil || strings.TrimSpace(body.Title) == "" || utf8.RuneCountInString(body.Title) > 120 {
			c.Status(400)
			return
		}
		q.Title = strings.TrimSpace(body.Title)
	case c.Request.Method == http.MethodPost:
		q.Promote = c.Param("turnId")
	default:
		q.Turn = c.Param("turnId")
		token := c.Query("pageToken")
		order := c.Query("order")
		limit, err := strconv.Atoi(c.DefaultQuery("pageSize", "20"))
		if err != nil || limit < 1 || limit > 100 || len(token) > 256 || (order != "" && order != "asc" && order != "desc") {
			c.Status(400)
			return
		}
		q.Limit = limit
		if q.Turn != "" {
			q.ReverseItems = order == "desc"
			if token != "" {
				q.Offset, err = strconv.Atoi(token)
				if err != nil || q.Offset < 0 {
					c.Status(400)
					return
				}
			}
		} else {
			q.Before = token
			q.Ascending = order == "asc"
		}
	}
	r, err := runner.GetInstance(nil)
	if err != nil {
		c.Status(503)
		return
	}
	data, err := r.Boxlite.ConsoleHistory(ctx, c.Param("boxId"), c.Param("agentId"), q)
	switch {
	case errors.Is(err, managed.ErrInvalidHistory):
		c.Status(400)
	case errors.Is(err, managed.ErrMissingTurn):
		c.Status(404)
	case errors.Is(err, managed.ErrNotQueued), errors.Is(err, managed.ErrBoxNotRunning):
		c.JSON(409, gin.H{"message": "Check that the Box is running and the selected message is still queued."})
	case err != nil:
		c.JSON(502, gin.H{"message": "Agent operation unavailable. Check the session before retrying."})
	case status:
		writeSessionStatus(c, data.(managed.HistoryPage))
	default:
		c.JSON(200, data)
	}
}

func writeSessionStatus(c *gin.Context, page managed.HistoryPage) {
	if len(page.Turns) == 0 {
		c.JSON(200, sessionStatus(nil, page.Queue))
		return
	}
	latest := page.Turns[0]
	if managed.IsCodexAgent(c.Param("agentId")) {
		c.JSON(200, gin.H{"id": latest.ID, "status": latest.Status})
		return
	}
	// Resolve the delivered input through the SDK, including requests owned
	// by child sessions. A later inbox entry must not mask a pending approval.
	ctx := c.Request.Context()
	box, agent, err := agentBoxLookup(lookupAgentBox).resolve(ctx, c.Param("boxId"), c.Param("agentId"))
	if err != nil {
		writeAgentError(c, err)
		return
	}
	defer runtime.KeepAlive(box)
	turn, err := agent.GetTurn(ctx, latest.ID)
	if err != nil {
		writeAgentError(c, err)
		return
	}
	state, err := turn.StateWithPresence()
	if err != nil {
		writeAgentError(c, err)
		return
	}
	record, err := agentTurnRecord(state)
	if err != nil {
		writeAgentError(c, err)
		return
	}
	c.JSON(200, sessionStatus(record, page.Queue))
}

func sessionStatus(record gin.H, queue []map[string]any) gin.H {
	if record == nil {
		record = gin.H{"id": "", "status": "idle"}
	}
	requests, _ := record["requests"].([]gin.H)
	if len(queue) > 0 && len(requests) == 0 {
		switch fmt.Sprint(record["status"]) {
		case "idle", "completed", "failed", "cancelled":
			return gin.H{"id": queue[0]["id"], "status": "queued"}
		}
	}
	return record
}
