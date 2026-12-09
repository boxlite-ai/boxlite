//go:build boxlite_integration

// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package controllers

import (
	"context"
	"encoding/json"
	"net/http"
	"net/url"
	"strings"
	"testing"
	"time"
)

func TestAgentVMResourceOwnership(t *testing.T) {
	ctx, cancel := context.WithTimeout(t.Context(), 3*time.Minute)
	defer cancel()
	vm := newAgentTestVM(t, ctx)
	collection, _, ok := strings.Cut(vm.agentPath, "/agents/")
	if !ok {
		t.Fatalf("unexpected agent path %q", vm.agentPath)
	}
	sibling, _ := vm.createAgent(t, ctx)
	if sibling == vm.agentID {
		t.Fatal("expected two distinct OpenCode sessions")
	}

	sent, err := vm.request(ctx, http.MethodPost, vm.agentPath+"/turns", `{"text":"check this turn"}`)
	if err != nil {
		t.Fatal(err)
	}
	defer sent.Body.Close()
	var created struct {
		ID      string `json:"id"`
		AgentID string `json:"agent_id"`
	}
	if err := json.NewDecoder(sent.Body).Decode(&created); err != nil || sent.StatusCode != 201 || created.ID == "" || created.AgentID != vm.agentID {
		t.Fatalf("create turn status=%d response=%+v err=%v", sent.StatusCode, created, err)
	}
	turnPath := "/turns/" + url.PathEscape(created.ID)
	siblingAgent := collection + "/agents/" + url.PathEscape(sibling)
	for _, tc := range []struct {
		name, method, path, body string
		status                   int
		code                     string
	}{
		{"owner can read", "GET", sent.Header.Get("Location"), "", 200, ""},
		{"other agent cannot read turn", "GET", siblingAgent + turnPath, "", 404, "not_found"},
		{"empty turn scope", "GET", vm.agentPath + "/events?turn_id=", "", 404, "not_found"},
		{"missing box", "GET", "/v1/boxes/missingBox/agents/" + vm.agentID + turnPath, "", 404, "not_found"},
		{"encoded slash in agent id", "GET", collection + "/agents/a%2Fb" + turnPath, "", 404, "not_found"},
		{"request control unsupported", "POST", vm.agentPath + "/requests/r1/respond", `{"response":{"type":"answer","text":"yes"}}`, 400, "unsupported"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			res, err := vm.request(ctx, tc.method, tc.path, tc.body)
			if err != nil {
				t.Fatal(err)
			}
			defer res.Body.Close()
			var body struct {
				ID      string           `json:"id"`
				AgentID string           `json:"agent_id"`
				Error   agentErrorDetail `json:"error"`
			}
			if err := json.NewDecoder(res.Body).Decode(&body); err != nil || res.StatusCode != tc.status || body.Error.Code != tc.code {
				t.Fatalf("status=%d, response=%+v, decode=%v", res.StatusCode, body, err)
			}
			if tc.status == 200 && (body.ID != created.ID || body.AgentID != created.AgentID) {
				t.Fatalf("unexpected owner or turn: %+v", body)
			}
		})
	}
}
