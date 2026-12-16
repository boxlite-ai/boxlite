//go:build boxlite_dev

// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package controllers

import (
	"context"
	"encoding/json"
	"errors"
	"log/slog"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	commonerrors "github.com/boxlite-ai/common-go/pkg/errors"
	"github.com/boxlite-ai/runner/cmd/runner/config"
	"github.com/boxlite-ai/runner/internal/metrics"
	client "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/boxlite-ai/runner/pkg/common"
	"github.com/boxlite-ai/runner/pkg/runner"
	"github.com/boxlite-ai/runner/pkg/services"
	"github.com/gin-gonic/gin"
)

func TestIntegrationBoxLifecycleHTTP(t *testing.T) {
	_, _ = config.GetConfig()
	c, err := client.NewClient(t.Context(), client.ClientConfig{HomeDir: t.TempDir()})
	if err != nil {
		var runtimeErr *sdk.Error
		if errors.As(err, &runtimeErr) && runtimeErr.Code == sdk.ErrUnsupported {
			t.Skipf("virtualization prerequisite unavailable: %v", err)
		}
		t.Fatal(err)
	}
	defer c.Close()
	r, err := runner.GetInstance(nil)
	if err != nil {
		r, err = runner.GetInstance(&runner.RunnerInstanceConfig{})
		if err != nil {
			t.Fatal(err)
		}
	}
	previous := *r
	defer func() { *r = previous }()
	r.Boxlite = c
	r.BoxService = services.NewBoxService(slog.Default(), c)
	r.MetricsCollector = metrics.NewCollector(metrics.CollectorConfig{Logger: slog.Default(), Boxlite: c, BoxliteHomeDir: c.HomeDir(), WindowSize: 1})

	router := gin.New()
	router.Use(commonerrors.NewErrorMiddleware(common.HandlePossibleDockerError))
	router.POST("/boxes", Create)
	router.GET("/boxes/:boxId", Info)
	router.POST("/boxes/:boxId/start", Start)
	router.POST("/boxes/:boxId/stop", Stop)
	router.POST("/boxes/:boxId/recover", Recover)
	router.POST("/boxes/:boxId/network-settings", UpdateNetworkSettings)
	router.POST("/boxes/:boxId/destroy", Destroy)
	router.GET("/v1/boxes/:boxId/metrics", BoxliteMetrics)
	router.GET("/v1/boxes/:boxId/files", BoxliteFileDownload)
	router.PUT("/v1/boxes/:boxId/files", BoxliteFileUpload)
	router.POST("/v1/boxes/:boxId/exec", BoxliteExec)
	router.GET("/v1/boxes/:boxId/executions", BoxliteListExecutions)
	router.PUT("/v1/boxes/:boxId/network/outbound", BoxliteSetOutboundNetwork)
	router.Handle("CONNECT", "/v1/boxes/:boxId/network/tunnel", BoxliteNetworkTunnel(slog.Default()))
	router.GET("/info", RunnerInfo)
	request := func(method, path, body string, status int, contains string) string {
		t.Helper()
		w := httptest.NewRecorder()
		router.ServeHTTP(w, httptest.NewRequest(method, path, strings.NewReader(body)))
		if w.Code != status || !json.Valid(w.Body.Bytes()) || !strings.Contains(w.Body.String(), contains) {
			t.Fatalf("%s %s: %d %s, want %d containing %q", method, path, w.Code, w.Body, status, contains)
		}
		return w.Body.String()
	}
	const path = "/boxes/lifecycle"
	const v1 = "/v1" + path
	request("GET", v1+"/files", "", 400, "path query parameter required")
	request("PUT", v1+"/files", "", 400, "path query parameter required")
	request("GET", v1+"/files?path=/missing", "", 404, "not_found")
	request("POST", v1+"/exec", `{"command":"true"}`, 502, "upstream_unavailable")
	request("CONNECT", v1+"/network/tunnel?port=80", "", 502, "guest tunnel unavailable")
	request("PUT", v1+"/network/outbound", `{"mode":"disabled"}`, 404, "not_found")
	ctx, cancel := context.WithCancel(t.Context())
	cancel()
	w := httptest.NewRecorder()
	router.ServeHTTP(w, httptest.NewRequestWithContext(ctx, "GET", "/info", nil))
	if w.Code != 500 || !strings.Contains(w.Body.String(), "timeout collecting metrics") {
		t.Fatalf("cancelled metrics request: %d %s", w.Code, w.Body)
	}
	request("GET", path, "", 200, `"state":"unknown"`)
	request("GET", "/v1/boxes/lifecycle/metrics", "", 404, "metrics failed")
	request("POST", path+"/start", `{"bad":123}`, 400, "invalid_argument")
	request("POST", path+"/start", `{}`, 404, "not_found")
	request("POST", path+"/stop", `{"force":true}`, 404, "not_found")
	request("POST", "/boxes/bad..id/destroy", "", 400, "invalid box id")
	request("POST", "/boxes", `{"id":"demo","image":"alpine"}`, 400, "outboundEnabled is required")
	request("POST", "/boxes", `{"id":"bad..id","image":"alpine","outboundEnabled":false}`, 500, "invalid box id")

	defer c.Destroy(context.Background(), "lifecycle")
	request("POST", "/boxes", `{"id":"lifecycle","image":"alpine:latest","osUser":"root","memoryQuota":1,"storageQuota":2,"outboundEnabled":false,"skipStart":true}`, 201, `"daemonVersion":"boxlite"`)
	request("POST", path+"/start?token=test", `{"label":"demo"}`, 200, `"daemonVersion":"boxlite"`)
	request("POST", path+"/network-settings", `{"outboundEnabled":false}`, 501, "legacy network patches")
	// A rejected recovery must not destroy the running box.
	request("POST", path+"/recover", `{"memoryQuota":0.01,"outboundEnabled":false}`, 400, "invalid_argument")
	info := request("GET", path, "", 200, `"state":"started"`)
	if !jsonEqual(t, info, `{"state":"started","daemonVersion":"boxlite"}`) {
		t.Fatalf("running info = %s", info)
	}
	request("GET", "/v1/boxes/lifecycle/metrics", "", 200, `"commands_executed_total"`)
	result := request("POST", v1+"/exec", `{"command":"/bin/sh","args":["-c","exit 7"]}`, 201, "execution_id")
	var started ExecResponse
	if err := json.Unmarshal([]byte(result), &started); err != nil || started.ExecutionID == "" {
		t.Fatalf("invalid execution response: %s", result)
	}
	execution, err := execManager.GetForBox(started.ExecutionID, "lifecycle")
	if err != nil {
		t.Fatal(err)
	}
	select {
	case <-execution.Done:
		if execution.ExitCode != 7 || execution.Err != nil {
			t.Fatalf("execution result: %d, %v", execution.ExitCode, execution.Err)
		}
	case <-time.After(15 * time.Second):
		t.Fatal("guest command did not exit")
	}
	request("GET", v1+"/executions", "", 200, `"is_main_session":true`)
	request("POST", path+"/stop", "", 200, `"Box stopped"`)
	request("CONNECT", v1+"/network/tunnel?port=80", "", 409, "box_not_running")
	if info := request("GET", path, "", 200, `"state":"stopped"`); strings.Contains(info, "daemonVersion") {
		t.Fatalf("stopped info advertises a daemon: %s", info)
	}
	request("POST", path+"/destroy", "", 200, `"Box destroyed"`)
	request("GET", path, "", 200, `"state":"unknown"`)
}
