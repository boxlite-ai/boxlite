// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package controllers

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"runtime"
	"strings"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	managed "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/boxlite-ai/runner/pkg/models"
	"github.com/boxlite-ai/runner/pkg/models/enums"
	"github.com/boxlite-ai/runner/pkg/runner"
	"github.com/gin-gonic/gin"
)

type agentControlOperation int

const (
	closeAgent agentControlOperation = iota
	interruptAgentTurn
)

type agentBoxLookup func(context.Context, string) (*boxlite.Box, error)

func lookupAgentBox(ctx context.Context, boxID string) (*boxlite.Box, error) {
	r, err := runner.GetInstance(nil)
	if err != nil {
		return nil, err
	}
	return r.Boxlite.GetBox(ctx, boxID)
}

func agentBoxInfo(ctx context.Context, boxID string) (models.BoxInfo, error) {
	r, err := runner.GetInstance(nil)
	if err != nil {
		return models.BoxInfo{}, err
	}
	return r.Boxlite.GetBoxInfo(ctx, boxID)
}

var errAgentBoxNotRunning = &boxlite.Error{Code: boxlite.ErrInvalidState, Message: "Box is not running; start it first"}

// refuseStoppedBox answers a read from the Box's recorded state. The Runner
// makes a new handle for every lookup of a stopped Box and never frees it, so
// polling one must not reach the lookup. A failed state read, or an unknown
// state, is left for the lookup to report.
func refuseStoppedBox(boxInfo func(context.Context, string) (models.BoxInfo, error)) gin.HandlerFunc {
	return func(c *gin.Context) {
		info, err := boxInfo(c.Request.Context(), c.Param("boxId"))
		if err == nil && info.BoxState != enums.BoxStateStarted && info.BoxState != enums.BoxStateUnknown {
			c.Abort()
			writeAgentError(c, errAgentBoxNotRunning)
		}
	}
}

// whileRunning refuses a Box that is not running, because agent work starts a
// stopped one. The Runner's cached handle cannot boot its Box again, so a stop
// after this check fails the read. Only a Box the Runner has not used since it
// started has a fresh handle, which leaves a short window. A Box paused for a
// snapshot is up.
func (lookup agentBoxLookup) whileRunning() agentBoxLookup {
	return func(ctx context.Context, boxID string) (*boxlite.Box, error) {
		box, err := lookup(ctx, boxID)
		if err != nil {
			return nil, err
		}
		info, err := box.Info(ctx)
		if err != nil {
			return nil, err
		}
		if info.State != boxlite.StateRunning && info.State != boxlite.StatePaused {
			return nil, errAgentBoxNotRunning
		}
		return box, nil
	}
}

func (lookup agentBoxLookup) resolve(ctx context.Context, boxID, agentID string) (*boxlite.Box, *boxlite.Agent, error) {
	box, err := lookup(ctx, boxID)
	if err != nil {
		return nil, nil, err
	}
	if managed.IsCodexAgent(agentID) {
		if err := managed.PrepareCodex(ctx, box); err != nil {
			return nil, nil, err
		}
	}
	agent, err := box.Agents().Get(ctx, agentID)
	if err != nil {
		return nil, nil, err
	}
	return box, agent, nil
}

// RegisterAgentRoutes mounts the Agent API on the authenticated Box routes.
func RegisterAgentRoutes(group *gin.RouterGroup, shutdown context.Context) {
	registerAgentRoutes(group, shutdown, lookupAgentBox, refuseStoppedBox(agentBoxInfo))
}

// registerAgentRoutes runs readGuards before each read that needs a running Box.
func registerAgentRoutes(group *gin.RouterGroup, shutdown context.Context, lookup agentBoxLookup, readGuards ...gin.HandlerFunc) {
	group.Use(func(ctx *gin.Context) {
		if strings.ContainsRune(ctx.Param("boxId"), 0) {
			ctx.Abort()
			invalidAgentInput(ctx, errors.New("Box ID contains NUL"))
		}
	}, limitAgentJSONBody)
	agentResources().register(group, lookup)
	const agent = "/:boxId/agents/:agentId"
	const turn = agent + "/turns/:turnId"
	reads, running := group.Group("", readGuards...), lookup.whileRunning()
	reads.GET("/:boxId/agents", running.list)
	reads.GET(agent+"/state", running.getState)
	reads.GET(agent+"/items", running.items)
	group.GET(agent+"/status", agentPreview)
	group.GET(agent+"/turns", agentPreview)
	group.GET(turn+"/items", agentPreview)
	group.PATCH(agent, agentPreview)
	group.POST(turn+"/promote", agentPreview)
	group.POST(agent+"/close", lookup.control(closeAgent))
	group.POST(agent+"/turns", lookup.send)
	group.GET(turn, lookup.getTurn)
	group.POST(turn+"/interrupt", lookup.control(interruptAgentTurn))
	group.POST(turn+"/steer", lookup.steer)
	group.POST(agent+"/requests/:requestId/respond", lookup.respond)
	group.GET(agentEventsRoute, agentEventsHandler(shutdown, lookup.openEvents, agentHeartbeatInterval, agentWriteTimeout))
}

func (lookup agentBoxLookup) performControl(ctx context.Context, operation agentControlOperation, boxID, agentID, turnID string, options boxlite.AgentControlOptions) error {
	box, agent, err := lookup.resolve(ctx, boxID, agentID)
	if err != nil {
		return err
	}
	defer runtime.KeepAlive(box)
	defer runtime.KeepAlive(agent)
	if operation == closeAgent {
		return agent.Close(ctx, options)
	}
	turn, err := agent.GetTurn(ctx, turnID)
	if err != nil {
		return err
	}
	defer runtime.KeepAlive(turn)
	return turn.Interrupt(ctx, options)
}

func (lookup agentBoxLookup) control(operation agentControlOperation) gin.HandlerFunc {
	return func(ctx *gin.Context) {
		options, err := readAgentControl(ctx.Request)
		if err != nil {
			invalidAgentInput(ctx, err)
			return
		}
		if err := lookup.performControl(ctx.Request.Context(), operation, ctx.Param("boxId"), ctx.Param("agentId"), ctx.Param("turnId"), options); err != nil {
			writeAgentError(ctx, err)
			return
		}
		ctx.Status(http.StatusNoContent)
	}
}

func (lookup agentBoxLookup) steerTurn(ctx context.Context, boxID, agentID, turnID, text string, options boxlite.AgentControlOptions) (*boxlite.AgentSteeringReceipt, error) {
	box, agent, err := lookup.resolve(ctx, boxID, agentID)
	if err != nil {
		return nil, err
	}
	defer runtime.KeepAlive(box)
	defer runtime.KeepAlive(agent)
	turn, err := agent.GetTurn(ctx, turnID)
	if err != nil {
		return nil, err
	}
	defer runtime.KeepAlive(turn)
	return turn.Steer(ctx, text, options)
}

func (lookup agentBoxLookup) steer(ctx *gin.Context) {
	options, err := agentControlOptions(ctx.Request)
	if err != nil {
		invalidAgentInput(ctx, err)
		return
	}
	body, err := readAgentObject(ctx.Request.Body, "text")
	if err != nil {
		invalidAgentInput(ctx, err)
		return
	}
	text, err := requiredAgentField[string](body, "text")
	if err != nil {
		invalidAgentInput(ctx, err)
		return
	}
	receipt, err := lookup.steerTurn(ctx.Request.Context(), ctx.Param("boxId"), ctx.Param("agentId"), ctx.Param("turnId"), text, options)
	if err != nil {
		writeAgentError(ctx, err)
		return
	}
	ctx.JSON(http.StatusOK, gin.H{"id": receipt.ID, "turn_id": receipt.TurnID, "status": receipt.Status})
}

func agentControlOptions(request *http.Request) (boxlite.AgentControlOptions, error) {
	var options boxlite.AgentControlOptions
	if values, exists := request.Header[http.CanonicalHeaderKey("Idempotency-Key")]; exists {
		if len(values) != 1 || len(values[0]) == 0 || len(values[0]) > 256 {
			return options, errors.New("invalid idempotency key")
		}
		for _, ch := range values[0] {
			if ch < '!' || ch > '~' {
				return options, errors.New("invalid idempotency key")
			}
		}
		options.IdempotencyKey = values[0]
	}
	return options, nil
}

func readAgentControl(request *http.Request) (boxlite.AgentControlOptions, error) {
	options, err := agentControlOptions(request)
	if err != nil {
		return options, err
	}
	body := &struct{}{}
	decoder := json.NewDecoder(request.Body)
	decoder.DisallowUnknownFields()
	if err := decoder.Decode(&body); err != nil {
		if errors.Is(err, io.EOF) {
			return options, nil
		}
		return options, agentJSONReadError(err, "invalid JSON body")
	}
	if body == nil {
		return options, errors.New("body must be an object")
	}
	if err := decoder.Decode(&struct{}{}); !errors.Is(err, io.EOF) {
		return options, agentJSONReadError(err, "unexpected trailing JSON")
	}
	return options, nil
}
