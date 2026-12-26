// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

package controllers

import (
	"net/http"
	"net/http/httptest"
	"testing"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/boxlite-ai/runner/pkg/common"
	"github.com/gin-gonic/gin"
)

func TestBoxliteAttachReaderConflict(t *testing.T) {
	previous := resolveAttachExec
	defer func() { resolveAttachExec = previous }()
	resolveAttachExec = func(*gin.Context, string, string) (attachExec, error) {
		return nil, &sdk.Error{Code: sdk.ErrAlreadyExists, Message: "output reader already claimed"}
	}
	w := runHandler(http.MethodGet, "/attach", "/attach", nil, BoxliteExecAttach)
	assertAttachRefusal(t, w.Result(), http.StatusConflict, "invalid_state")
}

func TestBoxliteAttachLostTransportRefusal(t *testing.T) {
	exec := managedExecAttach{me: &boxlite.ManagedExec{Done: make(chan struct{})}}
	defer withStubExec(t, "execution", exec)()
	exec.MarkConnected()
	defer exec.MarkDisconnected()
	session := exec.AttachState().Sessions
	refuse := func() *http.Response {
		return runHandler(http.MethodGet, "/:execId/attach", "/execution/attach", nil, BoxliteExecAttach).Result()
	}

	// A late failure from an older session must not make a live slot retryable.
	counter := common.ExecAttachRefusals.WithLabelValues("transport_lost")
	before := counterValue(t, counter)
	exec.MarkAttachTransportLost(session - 1)
	assertAttachRefusal(t, refuse(), http.StatusConflict, "invalid_state")
	exec.MarkAttachTransportLost(session)
	assertAttachRefusal(t, refuse(), http.StatusServiceUnavailable, "upstream_unavailable")
	if counterValue(t, counter) != before+1 {
		t.Error("only the current session's loss should count as a transport refusal")
	}
	if state := exec.AttachState(); !state.Connected || !state.TransportLost || state.Sessions != session {
		t.Fatalf("refused attach changed the slot during teardown: %+v", state)
	}
}

func TestBoxliteAttachResolverPanic(t *testing.T) {
	previous := resolveAttachExec
	defer func() { resolveAttachExec = previous }()
	resolveAttachExec = func(*gin.Context, string, string) (attachExec, error) {
		panic("resolution failed before upgrade")
	}
	router := gin.New()
	router.Use(gin.RecoveryWithWriter(nil))
	router.GET("/attach", BoxliteExecAttach)
	w := httptest.NewRecorder()
	router.ServeHTTP(w, httptest.NewRequest(http.MethodGet, "/attach", nil))
	if code := w.Result().Header.Get("X-BoxLite-Error-Code"); w.Code != http.StatusInternalServerError || code != "internal" {
		t.Fatalf("recovered handshake: HTTP %d, error code %q", w.Code, code)
	}
}
