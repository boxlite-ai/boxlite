// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package controllers

import (
	"errors"
	"net/http"
	"runtime"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	managed "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/gin-gonic/gin"
)

type agentResourceSDK struct {
	state  func(*boxlite.Agent) (*boxlite.AgentStateWithPresence, error)
	config func(*boxlite.Agent) (*boxlite.AgentConfigWithPresence, error)
}

func agentResources() agentResourceSDK {
	return agentResourceSDK{state: (*boxlite.Agent).StateWithPresence, config: (*boxlite.Agent).ConfigWithPresence}
}

func (sdk agentResourceSDK) register(group *gin.RouterGroup, lookup agentBoxLookup) {
	group.POST("/:boxId/agents", func(c *gin.Context) {
		request, err := readAgentCreate(c.Request.Body)
		if err != nil {
			invalidAgentInput(c, err)
			return
		}
		control, err := agentControlOptions(c.Request)
		if err != nil {
			invalidAgentInput(c, err)
			return
		}
		ctx := c.Request.Context()
		box, err := lookup(ctx, c.Param("boxId"))
		if err != nil {
			writeAgentError(c, err)
			return
		}
		defer runtime.KeepAlive(box)
		options := boxlite.AgentCreateOptionsWithPresence{
			Cwd: request.Cwd, Config: request.Config, IdempotencyKey: control.IdempotencyKey,
		}
		if request.Agent == "codex" {
			if err := managed.PrepareCodex(ctx, box); err != nil {
				writeAgentError(c, err)
				return
			}
		}
		agent, err := box.Agents().CreateWithPresence(ctx, request.Agent, options)
		if err != nil {
			writeAgentError(c, err)
			return
		}
		sdk.writeResource(c, agent, http.StatusCreated)
	})
	group.GET("/:boxId/agents", lookup.whileRunning().list)
	group.GET("/:boxId/agents/:agentId", func(c *gin.Context) {
		box, agent, err := lookup.resolve(c.Request.Context(), c.Param("boxId"), c.Param("agentId"))
		if err != nil {
			writeAgentError(c, err)
			return
		}
		defer runtime.KeepAlive(box)
		sdk.writeResource(c, agent, http.StatusOK)
	})
}

func (sdk agentResourceSDK) writeResource(c *gin.Context, agent *boxlite.Agent, status int) {
	stateRecord, err := sdk.stateRecord(agent)
	if err != nil {
		writeAgentError(c, err)
		return
	}

	config, err := sdk.config(agent)
	if err != nil {
		writeAgentError(c, err)
		return
	}
	caps, err := agent.Capabilities()
	if err != nil {
		writeAgentError(c, err)
		return
	}
	var retention *float64
	if caps.IdempotencyRetention != nil {
		seconds := caps.IdempotencyRetention.Seconds()
		retention = &seconds
	}
	if status == http.StatusCreated {
		setCreatedAgentLocation(c, agent.ID())
	}
	c.JSON(status, gin.H{
		"id": agent.ID(), "agent": agent.Implementation(), "config": config, "state": stateRecord,
		"capabilities": gin.H{
			"operations": agentStrings(caps.Operations), "input_kinds": agentStrings(caps.InputKinds),
			"max_queued_turns": caps.MaxQueuedTurns, "max_pending_steering": caps.MaxPendingSteering, "idempotency_retention_seconds": retention,
		},
	})
}

func (sdk agentResourceSDK) stateRecord(agent *boxlite.Agent) (gin.H, error) {
	state, err := sdk.state(agent)
	if err != nil {
		var sdkErr *boxlite.Error
		if errors.As(err, &sdkErr) && sdkErr.Code == boxlite.ErrUnsupported {
			// Adapters may implement the other operations without a state query.
			return nil, nil
		}
		return nil, err
	}
	return agentStateRecord(state)
}

func agentStateRecord(state *boxlite.AgentStateWithPresence) (gin.H, error) {
	requests, err := agentRequestRecords(state.Requests)
	if err != nil {
		return nil, err
	}
	return gin.H{
		"id": state.ID, "status": state.Status, "cursor": state.Cursor, "active_turn_id": state.ActiveTurnID,
		"queued_turn_ids": agentStrings(state.QueuedTurnIDs), "requests": requests, "steering": agentSteeringRecords(state.Steering),
	}, nil
}

func agentStrings(items []string) []string {
	if items == nil {
		return []string{}
	}
	return items
}
