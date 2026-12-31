//go:build boxlite_dev

// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"slices"
	"strings"
	"sync/atomic"
	"testing"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/containerd/errdefs"
)

func TestRunnerClientIdleGuestControls(t *testing.T) {
	for _, state := range []string{"configured", "stopped", "paused", "failed"} {
		t.Run(state, func(t *testing.T) {
			c := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
				if r.Method != http.MethodGet || r.URL.Path != "/v1/boxes/public" {
					t.Errorf("unexpected request: %s %s", r.Method, r.URL)
				}
				writeClientBox(w, state)
			})
			ctx := t.Context()
			status, err := c.SSHStatus(ctx, "public")
			if state == "configured" || state == "stopped" {
				if err != nil || status == nil || *status != (sdk.SSHStatus{}) {
					t.Errorf("idle SSHStatus = %+v, %v", status, err)
				}
			} else if status != nil || !errors.Is(err, ErrBoxNotRunning) {
				t.Errorf("SSHStatus = %+v, %v", status, err)
			}
			if conn, err := c.DialGuestPort(ctx, "public", 80); conn != nil || !errors.Is(err, ErrBoxNotRunning) {
				t.Errorf("DialGuestPort = %v, %v", conn, err)
			}
			if metrics, err := c.BoxMetrics(ctx, "public"); metrics != nil || !errors.Is(err, ErrBoxNotRunning) {
				t.Errorf("BoxMetrics = %+v, %v", metrics, err)
			}
			err = c.SetOutboundNetwork(ctx, "public", sdk.OutboundNetworkSpec{Mode: sdk.NetworkModeDisabled})
			var cause *sdk.Error
			if !errors.As(err, &cause) || cause.Code != sdk.ErrInvalidState {
				t.Errorf("SetOutboundNetwork = %v", err)
			}
			if len(c.boxes) != 0 {
				t.Fatal("idle guest operations fetched a bootable handle")
			}
		})
	}
}

func TestDisableOutboundAfterRouteLoss(t *testing.T) {
	t.Setenv("BOXLITE_GCP_NETWORK", "")
	t.Setenv("BOXLITE_GUEST_DUAL_STACK", "")
	mux := runningClientMux(t)
	var updates atomic.Int32
	mux.HandleFunc("PUT /v1/boxes/native/network/outbound", func(w http.ResponseWriter, r *http.Request) {
		var policy struct {
			Mode    sdk.NetworkMode
			DenyNet []string `json:"deny_net"`
		}
		if err := json.NewDecoder(r.Body).Decode(&policy); err != nil {
			t.Error(err)
		}
		if policy.Mode != sdk.NetworkModeDisabled || !slices.Equal(policy.DenyNet, []string{"2001:db8::1"}) {
			t.Errorf("unexpected policy: %+v", policy)
		}
		updates.Add(1)
		fmt.Fprint(w, `{}`)
	})
	c := checkpointRESTClient(t, mux.ServeHTTP)
	policy := sdk.OutboundNetworkSpec{Mode: sdk.NetworkModeEnabled, DenyNet: []string{"2001:db8::1"}}
	if err := c.SetOutboundNetwork(t.Context(), "public", policy); err == nil || updates.Load() != 0 {
		t.Fatalf("enabled after route loss: %v", err)
	}
	policy.Mode = sdk.NetworkModeDisabled
	if err := c.SetOutboundNetwork(t.Context(), "public", policy); err != nil || updates.Load() != 1 {
		t.Fatalf("disable: %v, updates = %d", err, updates.Load())
	}
}

func TestRunnerClientRunningGuestControls(t *testing.T) {
	mux := runningClientMux(t)
	mux.HandleFunc("GET /v1/boxes/native/ssh", func(w http.ResponseWriter, r *http.Request) {
		fmt.Fprint(w, `{"enabled":true,"generation":4,"listen_address":"0.0.0.0:22","host_public_key":"public-key","host_key_fingerprint":"fingerprint"}`)
	})
	var updates atomic.Int32
	mux.HandleFunc("PUT /v1/boxes/native/network/outbound", func(w http.ResponseWriter, r *http.Request) {
		var policy struct {
			Mode     sdk.NetworkMode
			AllowNet []string `json:"allow_net"`
		}
		if err := json.NewDecoder(r.Body).Decode(&policy); err != nil {
			t.Error(err)
		}
		if policy.Mode != sdk.NetworkModeEnabled || !slices.Equal(policy.AllowNet, []string{"example.org", "192.0.2.0/24"}) {
			t.Errorf("outbound policy = %+v", policy)
		}
		updates.Add(1)
		fmt.Fprint(w, `{}`)
	})
	mux.HandleFunc("POST /v1/boxes/native/network/tunnel", func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Query().Get("port") == "8081" {
			fmt.Fprintf(w, `{"uri":"http://%s/connect"}`, r.Host)
			return
		}
		if r.URL.Query().Get("port") != "8080" {
			t.Errorf("unexpected tunnel request %s", r.URL)
		}
		http.NotFound(w, r)
	})
	mux.HandleFunc("/connect", func(w http.ResponseWriter, r *http.Request) {
		http.Error(w, "tunnel expired", http.StatusGone)
	})
	c := checkpointRESTClient(t, mux.ServeHTTP)
	ctx := t.Context()
	status, err := c.SSHStatus(ctx, "public")
	if err != nil || status == nil || !status.Enabled || status.Generation != 4 || status.HostKeyFingerprint != "fingerprint" {
		t.Fatalf("SSHStatus = %+v, %v", status, err)
	}
	policy := sdk.OutboundNetworkSpec{Mode: sdk.NetworkModeEnabled, AllowNet: []string{"example.org", "192.0.2.0/24"}}
	if err := c.SetOutboundNetwork(ctx, "public", policy); err != nil || updates.Load() != 1 {
		t.Fatalf("SetOutboundNetwork = %v, updates = %d", err, updates.Load())
	}
	policy.Mode = sdk.NetworkModeDisabled
	if err := c.SetOutboundNetwork(ctx, "public", policy); !errdefs.IsInvalidArgument(err) || updates.Load() != 1 {
		t.Errorf("disabled with allow list: %v, updates = %d", err, updates.Load())
	}
	if conn, err := c.DialGuestPort(ctx, "public", 0); conn != nil || err == nil || !strings.Contains(err.Error(), "prepare guest TCP tunnel to public port 0") {
		t.Errorf("zero port: %v, %v", conn, err)
	}
	if conn, err := c.DialGuestPort(ctx, "public", 8080); conn != nil || !sdk.IsNotFound(err) || !strings.Contains(err.Error(), "public port 8080") {
		t.Errorf("rejected tunnel: %v, %v", conn, err)
	}
	if conn, err := c.DialGuestPort(ctx, "public", 8081); conn != nil || err == nil || !strings.Contains(err.Error(), "connect guest TCP tunnel to public port 8081") {
		t.Errorf("expired tunnel: %v, %v", conn, err)
	}
}

func TestRunnerClientGuestLookupRaces(t *testing.T) {
	// The public name resolves, but the handle's native ID has disappeared.
	c := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
		switch r.Method + " " + r.URL.Path {
		case "GET /v1/boxes/public":
			writeClientBox(w, "running")
		case "GET /v1/boxes/native":
			http.NotFound(w, r)
		default:
			t.Errorf("unexpected request: %s %s", r.Method, r.URL)
			http.NotFound(w, r)
		}
	})
	ctx := t.Context()
	if conn, err := c.DialGuestPort(ctx, "public", 80); conn != nil || !sdk.IsNotFound(err) || !strings.Contains(err.Error(), "read state of box public") {
		t.Fatalf("handle recheck = %v, %v", conn, err)
	}
	// Subsequent calls encounter that same failure while checking the cache.
	if conn, err := c.DialGuestPort(ctx, "public", 80); conn != nil || !sdk.IsNotFound(err) {
		t.Errorf("cached dial = %v, %v", conn, err)
	}
	if status, err := c.SSHStatus(ctx, "public"); status != nil || !sdk.IsNotFound(err) {
		t.Errorf("cached SSHStatus = %+v, %v", status, err)
	}
	if err := c.SetOutboundNetwork(ctx, "public", sdk.OutboundNetworkSpec{Mode: sdk.NetworkModeEnabled}); !sdk.IsNotFound(err) {
		t.Errorf("cached policy update = %v", err)
	}
}
