// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package api

import (
	"encoding/json"
	"fmt"
	"log/slog"
	"net/http/httptest"
	"reflect"
	"strings"
	"testing"

	commonerrors "github.com/boxlite-ai/common-go/pkg/errors"
	"github.com/boxlite-ai/runner/pkg/api/controllers"
	"github.com/boxlite-ai/runner/pkg/common"
	"github.com/boxlite-ai/runner/pkg/runner"
	"github.com/gin-gonic/gin"
	"github.com/gin-gonic/gin/binding"
)

// The API package has no runtime singleton. Invalid requests should still get
// a binding error, not the internal error returned for an unavailable runner.
func TestBoxRequestsBeforeInitialization(t *testing.T) {
	previous := binding.Validator
	t.Cleanup(func() { binding.Validator = previous })
	binding.Validator = new(DefaultValidator)
	const create = `{"id":"demo","image":"alpine","osUser":"root","memoryQuota":1,"storageQuota":2,"outboundEnabled":false}`
	const recoverBody = `{"osUser":"root","errorReason":"storage limit","memoryQuota":1,"storageQuota":2,"outboundEnabled":false}`
	for _, tc := range []struct {
		handler gin.HandlerFunc
		body    string
		status  int
	}{
		{controllers.Create, `{}`, 400}, {controllers.Create, create, 500},
		{controllers.Destroy, "", 500}, {controllers.Info, "", 500},
		{controllers.UpdateNetworkSettings, `{"outboundEnabled":"yes"}`, 400}, {controllers.UpdateNetworkSettings, `{}`, 500},
		{controllers.Start, `{}`, 500}, {controllers.Stop, "", 500},
		{controllers.Recover, `{}`, 400}, {controllers.Recover, recoverBody, 500},
		{controllers.IsRecoverable, `{}`, 400}, {controllers.RunnerInfo, "", 500},
		{controllers.BoxliteMetrics, "", 500},
	} {
		r := gin.New()
		r.Use(commonerrors.NewErrorMiddleware(common.HandlePossibleDockerError))
		r.POST("/boxes/:boxId", tc.handler)
		w := httptest.NewRecorder()
		r.ServeHTTP(w, httptest.NewRequest("POST", "/boxes/demo", strings.NewReader(tc.body)))
		want := "runner instance not initialized"
		if tc.status == 400 {
			want = "invalid_argument"
		}
		if w.Code != tc.status || !strings.Contains(w.Body.String(), want) {
			t.Errorf("%s: %d %s, want %d containing %q", r.Routes()[0].Handler, w.Code, w.Body, tc.status, want)
		}
	}
}

func TestBoxliteRequestsWithoutRunner(t *testing.T) {
	_, unavailable := runner.GetInstance(nil)
	if unavailable == nil {
		t.Fatal("expected an uninitialized runner")
	}
	const internal = `{"error":{"message":"runner unavailable","type":"InternalError","code":"internal_error"}}`
	plain := fmt.Sprintf(`{"error":%q}`, unavailable.Error())
	ssh := `{"listen_address":"0.0.0.0:2222","host_private_key":"test","accounts":[{"login":"alice"}]}`
	policy := `{"mode":"enabled","allow_net":["example.com"]}`
	check := func(method, target string, handler gin.HandlerFunc, body string, status int, want string) {
		t.Helper()
		r := gin.New()
		path, _, _ := strings.Cut(target, "?")
		r.Handle(method, "/v1/boxes/:boxId"+path, handler)
		w := httptest.NewRecorder()
		r.ServeHTTP(w, httptest.NewRequest(method, "/v1/boxes/demo"+target, strings.NewReader(body)))
		var got, expected any
		if w.Code != status || json.Unmarshal(w.Body.Bytes(), &got) != nil || json.Unmarshal([]byte(want), &expected) != nil || !reflect.DeepEqual(got, expected) {
			t.Errorf("%s %s: got %d %s, want %d %s", method, target, w.Code, w.Body, status, want)
		}
	}
	check("POST", "/ssh", controllers.BoxliteSSHConfigure, ssh+strings.Repeat(" ", 64<<10-len(ssh)), 500, internal)
	check("POST", "/ssh/enable", controllers.BoxliteSSHEnable, "", 500, internal)
	check("GET", "/ssh", controllers.BoxliteSSHStatus, "", 500, internal)
	check("DELETE", "/ssh", controllers.BoxliteSSHDisable, "", 500, internal)
	check("PUT", "/network/outbound", controllers.BoxliteSetOutboundNetwork, policy+strings.Repeat(" ", 64<<10-len(policy)), 500, internal)
	check("PUT", "/network/outbound", controllers.BoxliteSetOutboundNetwork, `{"mode":"disabled"}`, 500, internal)
	execError := fmt.Sprintf(`{"error":{"code":"internal","message":%q,"type":"InternalError"}}`, unavailable.Error())
	check("POST", "/exec", controllers.BoxliteExec, `{"command":"true"}`, 500, execError)
	check("GET", "/executions", controllers.BoxliteListExecutions, "", 500, execError)
	check("PUT", "/files?path=/tmp/x", controllers.BoxliteFileUpload, "", 500, execError)
	check("GET", "/files?path=/tmp/x", controllers.BoxliteFileDownload, "", 500, execError)
	tunnel := controllers.BoxliteNetworkTunnel(slog.Default())
	for _, port := range []string{"1", "65535"} {
		check("CONNECT", "/network/tunnel?port="+port, tunnel, "", 500, plain)
	}
	for _, port := range []string{"65536", "-1", "1.5", ""} {
		check("CONNECT", "/network/tunnel?port="+port, tunnel, "", 400, fmt.Sprintf(`{"error":%q}`, fmt.Sprintf("invalid target port %q", port)))
	}
}

func TestAgentLookupBeforeInitialization(t *testing.T) {
	r := gin.New()
	controllers.RegisterAgentRoutes(r.Group("/v1/boxes"), t.Context())
	req := httptest.NewRequest("GET", "/v1/boxes/demo/agents/worker/turns/1", nil)
	req.Header.Set("X-Request-Id", "lookup-42")
	w := httptest.NewRecorder()
	r.ServeHTTP(w, req)
	var body struct {
		Error struct {
			Code, Message string
			RequestID     string `json:"request_id"`
		}
	}
	if err := json.Unmarshal(w.Body.Bytes(), &body); err != nil || w.Code != 500 ||
		body.Error.Code != "internal" || body.Error.Message != "internal error" || body.Error.RequestID != "lookup-42" {
		t.Fatalf("expected a redacted error with the request ID, got %d %s", w.Code, w.Body)
	}
}

func TestBoxRecoveryEligibility(t *testing.T) {
	r := gin.New()
	r.POST("/boxes/:boxId/is-recoverable", controllers.IsRecoverable)
	for reason, want := range map[string]bool{"write: no space left on device": true, "invalid credentials": false} {
		w := httptest.NewRecorder()
		r.ServeHTTP(w, httptest.NewRequest("POST", "/boxes/demo/is-recoverable", strings.NewReader(`{"errorReason":"`+reason+`"}`)))
		var got map[string]bool
		if err := json.Unmarshal(w.Body.Bytes(), &got); err != nil || w.Code != 200 || len(got) != 1 || got["recoverable"] != want {
			t.Errorf("%q: %d %s", reason, w.Code, w.Body)
		}
	}
}
