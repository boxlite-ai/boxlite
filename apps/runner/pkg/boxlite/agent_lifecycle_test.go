// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"context"
	"encoding/json"
	"io"
	"net/http"
	"strings"
	"testing"
	"testing/synctest"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
)

func TestAgentLifecycleOpenCodeEnvironment(t *testing.T) {
	const image = "ghcr.io/boxlite-ai/boxlite-agent-base:latest"
	mux := http.NewServeMux()
	mux.HandleFunc("POST /v1/boxes", func(w http.ResponseWriter, r *http.Request) {
		var req struct{ Env map[string]string }
		if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
			t.Error(err)
		}
		if req.Env["PATH"] != openCodeTarget+":/custom/bin" || req.Env["HOME"] != "" {
			t.Errorf("unexpected managed environment: %v", req.Env)
		}
		w.Header().Set("Content-Type", "application/json")
		_, _ = io.WriteString(w, checkpointWireBox("native", "public", "configured", image))
	})
	c := checkpointRESTClient(t, mux.ServeHTTP)
	// REST rejects host binds. Exercise the environment independently of the native mount.
	mounts := agentMounts{openCode: true}
	env := map[string]string{"PATH": "/custom/bin"}
	enabled, skip := true, true
	id, _, err := c.createWithMounts(t.Context(), dto.CreateBoxDTO{
		Id: "public", Image: image, Env: env,
		OutboundEnabled: &enabled, SkipStart: &skip,
	}, &mounts)
	if err != nil || id != "native" {
		t.Fatalf("create with OpenCode: id=%q, err=%v", id, err)
	}
	if len(env) != 1 || env["PATH"] != "/custom/bin" {
		t.Fatalf("create modified caller's environment: %v", env)
	}
}

func TestAgentLifecycleOpenCodeSharedFailureAllowsRetry(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		release := make(chan struct{})
		calls := 0
		box := serviceBox{id: t.Name(), exec: func(context.Context, string, ...string) (*sdk.ExecResult, error) {
			calls++
			if calls == 1 {
				<-release
				return &sdk.ExecResult{ExitCode: 1, Stderr: "private"}, nil
			}
			return &sdk.ExecResult{Stdout: "live"}, nil
		}}
		results := make(chan error, 2)
		for range 2 {
			go func() { results <- prepareOpenCode(t.Context(), box) }()
		}
		synctest.Wait()
		close(release)
		for range 2 {
			if err := <-results; !sdk.IsInvalidState(err) || strings.Contains(err.Error(), "private") {
				t.Fatalf("expected sanitized setup failure, got %v", err)
			}
		}
		if err := prepareOpenCode(t.Context(), box); err != nil || calls != 2 {
			t.Fatalf("retry after shared failure: calls=%d, err=%v", calls, err)
		}
	})
}
