// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package controllers

import (
	"bytes"
	"encoding/json"
	"fmt"
	"io"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
)

// The creation request distinguishes an explicit empty string from an omitted option.
type agentCreateRequest struct {
	Agent  string
	Cwd    *string
	Config boxlite.AgentConfigWithPresence
}

func readAgentCreate(r io.Reader) (agentCreateRequest, error) {
	var request agentCreateRequest
	body, err := readAgentObject(r, "agent", "options")
	if err != nil {
		return request, err
	}
	request.Agent, err = requiredAgentField[string](body, "agent")
	if err != nil || body["options"] == nil {
		return request, err
	}
	options, err := readAgentObject(bytes.NewReader(body["options"]), "cwd", "config")
	if err != nil {
		return request, err
	}
	if options["cwd"] != nil {
		cwd, err := requiredAgentField[string](options, "cwd")
		if err != nil {
			return request, err
		}
		request.Cwd = &cwd
	}
	if options["config"] != nil {
		request.Config, err = readAgentConfig(options["config"])
	}
	return request, err
}

func readAgentConfig(raw json.RawMessage) (boxlite.AgentConfigWithPresence, error) {
	var config boxlite.AgentConfigWithPresence
	fields, err := readAgentObject(bytes.NewReader(raw), "model", "reasoning", "instructions", "tools", "mcp", "permissions", "limits", "output_schema")
	if err != nil {
		return config, err
	}
	// AgentConfigInput treats null like omission. An empty string is an explicit
	// configuration value and must reach the adapter for validation.
	for key, dest := range map[string]**string{"model": &config.Model, "reasoning": &config.Reasoning, "instructions": &config.Instructions} {
		if value := fields[key]; value != nil && json.Unmarshal(value, dest) != nil {
			return config, fmt.Errorf("%s must be a string or null", key)
		}
	}
	for key, dest := range map[string]*[]string{"tools": &config.Tools, "mcp": &config.MCP} {
		if value := fields[key]; value != nil {
			var entries []*string
			if json.Unmarshal(value, &entries) != nil || entries == nil {
				return config, fmt.Errorf("%s must be a string array", key)
			}
			*dest = make([]string, 0, len(entries))
			for _, entry := range entries {
				if entry == nil {
					return config, fmt.Errorf("%s contains null", key)
				}
				*dest = append(*dest, *entry)
			}
		}
	}
	for key, dest := range map[string]*json.RawMessage{"permissions": &config.Permissions, "limits": &config.Limits, "output_schema": &config.OutputSchema} {
		if value := fields[key]; !bytes.Equal(value, []byte("null")) {
			*dest = value
		}
	}
	return config, nil
}
