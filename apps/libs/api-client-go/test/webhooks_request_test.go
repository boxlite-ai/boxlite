// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package test

import (
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"testing"

	apiclient "github.com/boxlite-ai/boxlite/libs/api-client-go"
)

func TestOrganizationWebhookCallback(t *testing.T) {
	const path = "/webhooks/organizations/org-1/callback"
	const destination = "https://example.org/receive?team=one"
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		switch r.Method + " " + r.URL.RequestURI() {
		case "PUT " + path:
			var body map[string]string
			if err := json.NewDecoder(r.Body).Decode(&body); err != nil || len(body) != 1 || body["url"] != destination {
				t.Errorf("unexpected callback body %v, %v", body, err)
			}
			if _, sent := r.Header[http.CanonicalHeaderKey("X-BoxLite-Organization-ID")]; sent {
				t.Error("sent an organization header when omitted")
			}
			w.WriteHeader(http.StatusAccepted)
			_ = json.NewEncoder(w).Encode(map[string]string{"url": destination, "status": "pending"})
		case "POST " + path + "/test":
			if body, err := io.ReadAll(r.Body); err != nil || len(body) != 0 {
				t.Errorf("test request must have an empty body, got %q, %v", body, err)
			}
			w.WriteHeader(http.StatusAccepted)
			_, _ = io.WriteString(w, `{"testId":"test-1","status":"pending"}`)
		case "GET " + path + "/tests/test-1":
			if r.Header.Get("X-BoxLite-Organization-ID") != "org-1" {
				t.Error("missing organization header")
			}
			_, _ = io.WriteString(w, `{"testId":"test-1","status":"success","httpStatus":204}`)
		default:
			t.Errorf("unexpected request %s %s", r.Method, r.URL)
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer server.Close()
	config := apiclient.NewConfiguration()
	config.Servers = apiclient.ServerConfigurations{{URL: server.URL}}
	api := apiclient.NewAPIClient(config).WebhooksAPI
	ctx := context.Background()
	save := api.SaveWebhookCallback(ctx, "org-1").SaveWebhookCallback(*apiclient.NewSaveWebhookCallback(destination))
	if result, _, err := save.Execute(); err != nil || result.GetStatus() != "pending" || result.GetUrl() != destination {
		t.Fatalf("save returned %v, %v", result, err)
	}
	test, _, err := api.TestWebhookCallback(ctx, "org-1").Execute()
	if err != nil || test.GetStatus() != "pending" {
		t.Fatalf("test returned %v, %v", test, err)
	}
	check := api.GetWebhookCallbackTest(ctx, "org-1", test.GetTestId()).XBoxLiteOrganizationID("org-1")
	if result, _, err := check.Execute(); err != nil || result.GetStatus() != "success" || result.GetHttpStatus() != 204 {
		t.Fatalf("result returned %v, %v", result, err)
	}
}
