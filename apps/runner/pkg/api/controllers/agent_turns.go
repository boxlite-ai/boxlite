// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package controllers

import (
	"context"
	"errors"
	"net/http"
	"net/url"
	"runtime"
	"strings"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/gin-gonic/gin"
)

func (lookup agentBoxLookup) send(c *gin.Context) {
	control, err := agentControlOptions(c.Request)
	if err != nil {
		invalidAgentInput(c, err)
		return
	}
	text, options, err := readAgentSend(c.Request.Body)
	if err != nil {
		invalidAgentInput(c, err)
		return
	}
	options.IdempotencyKey = control.IdempotencyKey
	lookup.writeTurn(c, http.StatusCreated, func(ctx context.Context, agent *boxlite.Agent) (*boxlite.AgentTurn, error) {
		return agent.Send(ctx, text, options)
	})
}

func (lookup agentBoxLookup) getTurn(c *gin.Context) {
	lookup.writeTurn(c, http.StatusOK, func(ctx context.Context, agent *boxlite.Agent) (*boxlite.AgentTurn, error) {
		return agent.GetTurn(ctx, c.Param("turnId"))
	})
}

func (lookup agentBoxLookup) respond(c *gin.Context) {
	control, err := agentControlOptions(c.Request)
	if err != nil {
		invalidAgentInput(c, err)
		return
	}
	response, err := readAgentResponse(c.Request.Body)
	if err != nil {
		invalidAgentInput(c, err)
		return
	}
	lookup.writeTurn(c, http.StatusOK, func(ctx context.Context, agent *boxlite.Agent) (*boxlite.AgentTurn, error) {
		return agent.Respond(ctx, c.Param("requestId"), response, control)
	})
}

func invalidAgentInput(c *gin.Context, err error) {
	closeUnreadAgentBody(c)
	var limit *http.MaxBytesError
	if !errors.As(err, &limit) {
		err = &boxlite.Error{Code: boxlite.ErrInvalidArgument, Message: err.Error()}
	}
	// The read deadline can cancel the request before we write the validation response.
	status, body := agentError(err, c.GetHeader("X-Request-Id"))
	c.JSON(status, body)
}

func (lookup agentBoxLookup) writeTurn(c *gin.Context, status int, operation func(context.Context, *boxlite.Agent) (*boxlite.AgentTurn, error)) {
	ctx := c.Request.Context()
	box, agent, err := lookup.resolve(ctx, c.Param("boxId"), c.Param("agentId"))
	if err != nil {
		writeAgentError(c, err)
		return
	}
	defer runtime.KeepAlive(box)
	turn, err := operation(ctx, agent)
	if err != nil {
		writeAgentError(c, err)
		return
	}
	state, err := turn.StateWithPresence()
	if err != nil {
		writeAgentError(c, err)
		return
	}
	body, err := agentTurnRecord(state)
	if err != nil {
		writeAgentError(c, err)
		return
	}
	if status == http.StatusCreated {
		setCreatedAgentLocation(c, state.ID)
	}
	c.JSON(status, body)
}

func setCreatedAgentLocation(c *gin.Context, id string) {
	escapeID := func(value string) string {
		return strings.ReplaceAll(url.PathEscape(value), "+", "%2B")
	}
	segments := strings.Split(c.FullPath(), "/")
	for i, segment := range segments {
		if key, param := strings.CutPrefix(segment, ":"); param {
			segments[i] = escapeID(c.Param(key))
		}
	}
	c.Header("Location", strings.Join(append(segments, escapeID(id)), "/"))
}

func agentRequestRecords(items []boxlite.AgentRequest) ([]gin.H, error) {
	requests := make([]gin.H, 0, len(items))
	for _, req := range items {
		var kind gin.H
		switch k := req.Kind.(type) {
		case boxlite.AgentQuestion:
			kind = gin.H{"type": "question", "text": k.Text, "schema": k.Schema}
		case boxlite.AgentPermission:
			kind = gin.H{"type": "permission", "tool": k.Tool, "arguments": k.Arguments}
		default:
			return nil, errors.New("unknown SDK agent request kind")
		}
		requests = append(requests, gin.H{"id": req.ID, "turn_id": req.TurnID, "kind": kind})
	}
	return requests, nil
}

func agentSteeringRecords(items []boxlite.AgentSteeringReceipt) []gin.H {
	steering := make([]gin.H, 0, len(items))
	for _, receipt := range items {
		steering = append(steering, gin.H{"id": receipt.ID, "turn_id": receipt.TurnID, "status": receipt.Status})
	}
	return steering
}

func agentTurnRecord(state *boxlite.AgentTurnStateWithPresence) (gin.H, error) {
	requests, err := agentRequestRecords(state.Requests)
	if err != nil {
		return nil, err
	}
	var result gin.H
	if r := state.Result; r != nil {
		result = gin.H{
			"turn_id": r.TurnID, "status": r.Status, "outcome": r.Outcome,
			"text": r.Text, "error": r.Error, "data": r.Data,
			"artifacts": r.Artifacts, "usage": r.Usage,
		}
	}
	return gin.H{
		"id": state.ID, "agent_id": state.AgentID, "status": state.Status, "cursor": state.Cursor,
		"result": result, "requests": requests, "steering": agentSteeringRecords(state.Steering),
	}, nil
}
