//go:build boxlite_integration

// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package controllers

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"slices"
	"sync"
	"testing"
	"time"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
)

// Measure handle resolution separately from the runner's complete send path.
// Creating and fetching the agent warms the Box's OpenCode service before sampling.
func TestAgentVMResolutionCost(t *testing.T) {
	ctx, cancel := context.WithTimeout(t.Context(), 12*time.Minute)
	defer cancel()
	vm := newAgentTestVM(t, ctx)
	agent, err := vm.box.Agents().Get(ctx, vm.agentID)
	if err != nil {
		t.Fatal(err)
	}
	resolve := func() (string, error) {
		_, err := vm.box.Agents().Get(ctx, vm.agentID)
		return "", err
	}
	get := func() (string, error) {
		resp, err := vm.request(ctx, http.MethodGet, vm.agentPath, "")
		if err != nil {
			return "", err
		}
		defer resp.Body.Close()
		var resource struct{ ID string }
		if err := json.NewDecoder(resp.Body).Decode(&resource); err != nil {
			return "", err
		}
		if resp.StatusCode != http.StatusOK || resource.ID != vm.agentID {
			return "", fmt.Errorf("get returned HTTP %d with ID %q", resp.StatusCode, resource.ID)
		}
		return resource.ID, nil
	}
	send := func() (string, error) {
		resp, err := vm.request(ctx, http.MethodPost, vm.agentPath+"/turns", `{"text":"measure send latency"}`)
		if err != nil {
			return "", err
		}
		defer resp.Body.Close()
		body, err := io.ReadAll(resp.Body)
		if err != nil {
			return "", err
		}
		if resp.StatusCode != http.StatusCreated {
			return "", fmt.Errorf("send returned HTTP %d: %s", resp.StatusCode, body)
		}
		var state struct {
			ID      string
			AgentID string `json:"agent_id"`
		}
		if err := json.Unmarshal(body, &state); err != nil {
			return "", err
		}
		if state.ID == "" || state.AgentID != vm.agentID || resp.Header.Get("Location") != vm.agentPath+"/turns/"+state.ID {
			return "", fmt.Errorf("unexpected turn identity %q under %q", state.ID, state.AgentID)
		}
		return state.ID, nil
	}
	for _, concurrent := range []int{1, 4} {
		measureAgentVMCalls(t, "SDK Agents.Get", concurrent, resolve)
		measureAgentVMCalls(t, "runner GET agent", concurrent, get)
		ids := measureAgentVMCalls(t, "runner POST turns", concurrent, send)
		// Drain work outside the timed interval before changing concurrency.
		for _, id := range ids {
			turn, err := agent.GetTurn(ctx, id)
			if err != nil {
				t.Fatal(err)
			}
			result, err := turn.Wait(ctx, boxlite.AgentWaitOptions{})
			if err != nil || result == nil || result.Status != boxlite.AgentTurnCompleted {
				t.Fatalf("wait for %s: %+v, %v", id, result, err)
			}
		}
	}
}

func measureAgentVMCalls(t *testing.T, operation string, concurrent int, call func() (string, error)) []string {
	t.Helper()
	const samples = 20
	var elapsed [samples]time.Duration
	var ids [samples]string
	var failures [samples]error
	var workers sync.WaitGroup
	start := make(chan struct{})
	for worker := range concurrent {
		workers.Add(1)
		go func() {
			defer workers.Done()
			<-start
			for i := worker; i < samples; i += concurrent {
				begin := time.Now()
				ids[i], failures[i] = call()
				elapsed[i] = time.Since(begin)
			}
		}()
	}
	close(start)
	workers.Wait()
	for i, err := range failures {
		if err != nil {
			t.Errorf("%s concurrency=%d sample=%d: %v", operation, concurrent, i+1, err)
		}
	}
	if t.Failed() {
		t.FailNow()
	}
	slices.Sort(elapsed[:])
	t.Logf("%s concurrency=%d samples=%d p50=%v p95=%v", operation, concurrent, samples,
		elapsed[9].Round(time.Millisecond), elapsed[18].Round(time.Millisecond))
	return ids[:]
}
