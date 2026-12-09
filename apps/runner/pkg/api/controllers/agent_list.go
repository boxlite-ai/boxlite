// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package controllers

import (
	"errors"
	"net/http"
	"net/url"
	"runtime"
	"strconv"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/gin-gonic/gin"
)

func agentListOptions(r *http.Request) (boxlite.AgentListOptions, error) {
	var options boxlite.AgentListOptions
	query, err := url.ParseQuery(r.URL.RawQuery)
	if err != nil {
		return options, err
	}
	for key, values := range query {
		if len(values) != 1 {
			return options, errors.New("duplicate pagination parameter")
		}
		switch key {
		case "pageSize":
			size, err := strconv.ParseUint(values[0], 10, 32)
			if err != nil || size < 1 || size > 1000 {
				return options, errors.New("pageSize must be between 1 and 1000")
			}
			options.PageSize = uint32(size)
		case "pageToken":
			if values[0] == "" {
				return options, errors.New("empty pageToken")
			}
			options.PageToken = values[0]
		default:
			return options, errors.New("unknown pagination parameter")
		}
	}
	return options, nil
}

func (lookup agentBoxLookup) listAgents(c *gin.Context) {
	options, err := agentListOptions(c.Request)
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
	page, err := box.Agents().List(ctx, options)
	if err != nil {
		writeAgentError(c, err)
		return
	}
	c.JSON(http.StatusOK, page)
}

func (lookup agentBoxLookup) listAgentTurns(c *gin.Context) {
	options, err := agentListOptions(c.Request)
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
	page, err := agent.ListTurns(ctx, options)
	if err != nil {
		writeAgentError(c, err)
		return
	}
	c.JSON(http.StatusOK, page)
}
