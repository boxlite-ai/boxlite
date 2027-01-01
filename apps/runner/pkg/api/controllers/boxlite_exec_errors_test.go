// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

package controllers

import (
	"context"
	"errors"
	"net/http"
	"strings"
	"testing"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/gin-gonic/gin"
)

func TestBoxliteExecClosedBox(t *testing.T) {
	withFreshExecManager(t)
	// A box with no native handle exercises the SDK's closed-box checks.
	withSyncExecTestStubs(t, func(_ context.Context, _ string) (*sdk.Box, error) {
		return &sdk.Box{}, nil
	}, nil, nil)

	w := runExecRequest(t, nil, `{"command":"true","sync":true}`)
	assertErrorEnvelope(t, w, http.StatusConflict, "InvalidStateError", "invalid_state")

	for _, tc := range []struct {
		path, target string
		handler      gin.HandlerFunc
	}{
		{"", "", BoxliteListExecutions},
		{"/:execId", "/unknown", BoxliteGetExecution},
		{"/:execId/attach", "/unknown/attach", BoxliteExecAttach},
	} {
		w := runHandler(http.MethodGet, "/v1/boxes/:boxId/executions"+tc.path, "/v1/boxes/box/executions"+tc.target, nil, tc.handler)
		assertErrorEnvelope(t, w, http.StatusConflict, "InvalidStateError", "invalid_state")
		if !strings.Contains(w.Body.String(), "box is closed") {
			t.Errorf("GET executions%s: %d %s", tc.target, w.Code, w.Body)
		}
	}
}

func TestBoxliteExecCachedFailureAfterBoxRemoval(t *testing.T) {
	exec := seedManagedExec(withFreshExecManager(t), "failed", &signalCapturingExec{})
	exec.Err = errors.New("wait failed")
	exec.ExitCode = -1
	close(exec.Done)
	withSyncExecTestStubs(t, func(_ context.Context, _ string) (*sdk.Box, error) {
		return nil, &sdk.Error{Code: sdk.ErrNotFound, Message: "box removed"}
	}, nil, nil)

	const path = "/v1/boxes/:boxId/executions/:execId"
	const target = "/v1/boxes/box/executions/failed"
	w := runHandler(http.MethodGet, path, target, nil, BoxliteGetExecution)
	want := `{"execution_id":"failed","status":"completed","exit_code":-1,"error_message":"wait failed"}`
	if w.Code != http.StatusOK || !jsonEqual(t, w.Body.String(), want) {
		t.Fatalf("cached exit: %d %s", w.Code, w.Body)
	}
	// Status can use the cache, but an attach must not claim a stale slot.
	w = runHandler(http.MethodGet, path+"/attach", target+"/attach", nil, BoxliteExecAttach)
	assertErrorEnvelope(t, w, http.StatusBadGateway, "UpstreamUnavailableError", "upstream_unavailable")
	if !strings.Contains(w.Body.String(), "box removed") || exec.AttachState().Sessions != 0 {
		t.Errorf("stale attach: %d %s, slot=%+v", w.Code, w.Body, exec.AttachState())
	}
}

type resizeRecordingExec struct {
	signalCapturingExec
	rows, cols int
}

func (e *resizeRecordingExec) ResizeTTY(_ context.Context, rows, cols int) error {
	e.rows, e.cols = rows, cols
	return nil
}

func TestBoxliteExecControlRequests(t *testing.T) {
	handle := &resizeRecordingExec{}
	exec := seedManagedExec(withFreshExecManager(t), "live", handle)
	const path = "/v1/boxes/:boxId/executions/:execId/"
	const target = "/v1/boxes/box/executions/live/"
	const dimensions = `{"rows":32,"cols":132}`
	for _, tc := range []struct {
		verb, body, message string
		handler             gin.HandlerFunc
	}{
		{"signal", `{"signal":"INT"}`, "invalid request:", BoxliteExecSignal},
		{"resize", `{"rows":-1}`, "invalid request:", BoxliteExecResize},
		{"resize", dimensions, "execution is not a TTY", BoxliteExecResize},
	} {
		w := runHandler(http.MethodPost, path+tc.verb, target+tc.verb, strings.NewReader(tc.body), tc.handler)
		if w.Code != http.StatusBadRequest || !strings.Contains(w.Body.String(), tc.message) {
			t.Errorf("%s %s: %d %s", tc.verb, tc.body, w.Code, w.Body)
		}
	}
	if len(handle.signals) != 0 || handle.rows != 0 || handle.cols != 0 {
		t.Fatal("rejected control request reached the handle")
	}
	exec.TTY = true
	w := runHandler(http.MethodPost, path+"resize", target+"resize", strings.NewReader(dimensions), BoxliteExecResize)
	if w.Code != http.StatusNoContent || w.Body.Len() != 0 || handle.rows != 32 || handle.cols != 132 {
		t.Errorf("resize: %d %s, rows=%d cols=%d", w.Code, w.Body, handle.rows, handle.cols)
	}
}

func TestBoxliteExecFailedKillRetainsExecution(t *testing.T) {
	mgr := withFreshExecManager(t)
	handle := &signalCapturingExec{killErr: errors.New("kill failed")}
	exec := seedManagedExec(mgr, "live", handle)
	w := runHandler(http.MethodDelete, "/v1/boxes/:boxId/executions/:execId", "/v1/boxes/box/executions/live", nil, BoxliteExecKill)
	if w.Code != http.StatusInternalServerError || !jsonEqual(t, w.Body.String(), `{"error":{"code":"internal","message":"kill failed","type":"InternalError"}}`) {
		t.Fatalf("kill: %d %s", w.Code, w.Body)
	}
	if got, ok := mgr.Get("live"); !ok || got != exec || handle.killCount.Load() != 1 {
		t.Fatalf("registered=%v same exec=%v kill calls=%d", ok, got == exec, handle.killCount.Load())
	}
}
