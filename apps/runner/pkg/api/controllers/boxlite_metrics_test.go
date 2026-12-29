package controllers

import (
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"testing"

	runnerboxlite "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/gin-gonic/gin"
)

func TestRespondMetricsErrorMapsNotRunningToConflict(t *testing.T) {
	gin.SetMode(gin.TestMode)
	w := httptest.NewRecorder()
	ctx, _ := gin.CreateTestContext(w)

	respondMetricsError(ctx, fmt.Errorf("%w: box-1 is stopped", runnerboxlite.ErrBoxNotRunning))

	if w.Code != http.StatusConflict {
		t.Fatalf("status = %d, want 409 (body=%s)", w.Code, w.Body.String())
	}
	var payload struct {
		Error struct {
			Code string `json:"code"`
			Type string `json:"type"`
		} `json:"error"`
	}
	if err := json.Unmarshal(w.Body.Bytes(), &payload); err != nil {
		t.Fatalf("unmarshal error body: %v", err)
	}
	if payload.Error.Code != "invalid_state" || payload.Error.Type != "InvalidStateError" {
		t.Fatalf("unexpected error envelope: %+v", payload)
	}
}
