// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package proxy

import (
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	common_errors "github.com/boxlite-ai/common-go/pkg/errors"
)

func checkPreviewError(t *testing.T, response previewResponse, status int, code string) {
	t.Helper()
	assertErrorResponse(t, response, status, code)
	if !strings.HasPrefix(response.Header.Get("Content-Type"), "application/json") {
		t.Errorf("Content-Type = %q", response.Header.Get("Content-Type"))
	}
}

func apiFailure(w http.ResponseWriter, status int, code, message string) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	_ = json.NewEncoder(w).Encode(common_errors.ErrorResponse{StatusCode: status, Code: code, Message: message})
}

func serveTunnelGrant(w http.ResponseWriter) {
	grant := tunnelGrant{ID: "tunnel", BoxID: wakeTestBoxID, Port: 3000, IsPublic: true, Generation: 1}
	_ = json.NewEncoder(w).Encode(tunnelAccessGrant{grant, boxBillingOwner{OrganizationID: "org"}})
}

func TestWakeLateSuccessOverridesTypedFailure(t *testing.T) {
	for _, status := range []int{401, 408, 422, 429, 500, 503} {
		t.Run(http.StatusText(status), func(t *testing.T) {
			runner := newFakeRunner(t)
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				if !strings.HasSuffix(r.URL.Path, "/ensure-ready") {
					serveTunnelGrant(w)
					return
				}
				runner.start()
				w.WriteHeader(status)
				_, _ = io.WriteString(w, `{"code":"engine_unavailable","boxId":"box"}`)
			}))
			t.Cleanup(server.Close)
			p := newWakeTestProxy(t, runner, &fakeAPI{server: server})
			if response := previewGet(t, p); response.Code != http.StatusOK || response.Body != "guest-ok" {
				t.Fatalf("late success lost after %d: %+v", status, response)
			}
		})
	}
}
