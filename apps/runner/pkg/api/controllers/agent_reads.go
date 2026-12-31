// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package controllers

import (
	"errors"
	"fmt"
	"net/http"
	"net/url"
	"runtime"
	"strconv"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	managed "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/gin-gonic/gin"
)

const maxAgentPageSize = 100

// readAgentPageQuery accepts each parameter at most once. Values reach the
// agent service in the Box, so unknown parameters are refused, not forwarded.
func readAgentPageQuery(rawQuery string, extra ...string) (boxlite.AgentPageOptions, url.Values, error) {
	var options boxlite.AgentPageOptions
	query, err := url.ParseQuery(rawQuery)
	if err != nil {
		return options, nil, errors.New("invalid query string")
	}
	allowed := map[string]bool{"pageSize": true, "pageToken": true}
	for _, name := range extra {
		allowed[name] = true
	}
	for name, values := range query {
		if !allowed[name] {
			return options, nil, fmt.Errorf("unknown query parameter %q", name)
		}
		if len(values) != 1 || values[0] == "" {
			return options, nil, fmt.Errorf("query parameter %q needs one value", name)
		}
	}
	if query.Has("pageSize") {
		size, err := strconv.ParseUint(query.Get("pageSize"), 10, 32)
		if err != nil || size < 1 || size > maxAgentPageSize {
			return options, nil, fmt.Errorf("pageSize must be an integer from 1 to %d", maxAgentPageSize)
		}
		options.PageSize = uint32(size)
	}
	options.PageToken = query.Get("pageToken")
	return options, query, nil
}

func (lookup agentBoxLookup) list(c *gin.Context) {
	options, query, err := readAgentPageQuery(c.Request.URL.RawQuery, "agent")
	if err == nil && !query.Has("agent") {
		err = errors.New(`query parameter "agent" is required`)
	}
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
	implementation := query.Get("agent")
	if implementation == "codex" {
		if err := managed.PrepareCodex(ctx, box); err != nil {
			writeAgentError(c, err)
			return
		}
	}
	page, err := box.Agents().List(ctx, implementation, options)
	if err != nil {
		writeAgentError(c, err)
		return
	}
	c.JSON(http.StatusOK, page)
}

func (lookup agentBoxLookup) getState(c *gin.Context) {
	if c.Request.URL.RawQuery != "" {
		invalidAgentInput(c, errors.New("agent state takes no query parameters"))
		return
	}
	ctx := c.Request.Context()
	box, agent, err := lookup.resolve(ctx, c.Param("boxId"), c.Param("agentId"))
	if err != nil {
		writeAgentError(c, err)
		return
	}
	defer runtime.KeepAlive(box)
	state, err := agent.GetStateWithPresence(ctx)
	if err != nil {
		writeAgentError(c, err)
		return
	}
	record, err := agentStateRecord(state)
	if err != nil {
		writeAgentError(c, err)
		return
	}
	c.JSON(http.StatusOK, record)
}

func (lookup agentBoxLookup) models(c *gin.Context) {
	if c.Request.URL.RawQuery != "" {
		invalidAgentInput(c, errors.New("agent models take no query parameters"))
		return
	}
	ctx := c.Request.Context()
	box, agent, err := lookup.resolve(ctx, c.Param("boxId"), c.Param("agentId"))
	if err != nil {
		writeAgentError(c, err)
		return
	}
	defer runtime.KeepAlive(box)
	models, err := agent.Models(ctx)
	if err != nil {
		writeAgentError(c, err)
		return
	}
	c.JSON(http.StatusOK, gin.H{"models": models})
}

func (lookup agentBoxLookup) items(c *gin.Context) {
	options, _, err := readAgentPageQuery(c.Request.URL.RawQuery)
	if err != nil {
		invalidAgentInput(c, err)
		return
	}
	ctx := c.Request.Context()
	box, agent, err := lookup.resolve(ctx, c.Param("boxId"), c.Param("agentId"))
	if err != nil {
		writeAgentError(c, err)
		return
	}
	defer runtime.KeepAlive(box)
	page, err := agent.Items(ctx, options)
	if err != nil {
		writeAgentError(c, err)
		return
	}
	c.JSON(http.StatusOK, page)
}
