// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"bytes"
	"context"
	"encoding/json"
	"io"
	"log/slog"
	"net/http"
	"strings"
	"sync/atomic"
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
		if req.Env["PATH"] != openCodeTarget+":/custom/bin" || req.Env["HOME"] != "/home/boxlite" {
			t.Errorf("unexpected managed environment: %v", req.Env)
		}
		w.Header().Set("Content-Type", "application/json")
		_, _ = io.WriteString(w, checkpointWireBox("native", "public", "configured", image))
	})
	c := checkpointRESTClient(t, mux.ServeHTTP)
	// REST rejects host binds. Exercise the environment independently of the bundle.
	mounts := agentMounts{openCode: installOpenCodeFixture(t, t.TempDir())}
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

func TestAgentLifecycleCodexCleanupIsBestEffort(t *testing.T) {
	useVolumeMountBasePath(t, t.TempDir())
	var removed atomic.Bool
	mux := http.NewServeMux()
	mux.HandleFunc("GET /v1/boxes/public", func(w http.ResponseWriter, r *http.Request) {
		http.Error(w, "lookup unavailable", http.StatusForbidden)
	})
	mux.HandleFunc("DELETE /v1/boxes/public", func(w http.ResponseWriter, r *http.Request) {
		removed.Store(true)
		w.WriteHeader(http.StatusNoContent)
	})
	c := checkpointRESTClient(t, mux.ServeHTTP)
	c.testAgentRoot = t.TempDir()
	var logs bytes.Buffer
	c.logger = slog.New(slog.NewTextHandler(&logs, nil))
	// An unresolved native ID falls back to the public name. The receipt
	// path is a nonempty directory, so cleanup cannot remove it.
	writeAgentFixture(t, codexReceipt(c.testAgentRoot, "public"), "keep")
	if err := c.Destroy(t.Context(), "public"); err != nil || !removed.Load() {
		t.Fatalf("destroy: removed=%t, err=%v", removed.Load(), err)
	}
	for _, want := range []string{"cannot resolve native ID for Codex receipt cleanup", "cannot remove Codex bind receipt"} {
		if !strings.Contains(logs.String(), want) {
			t.Errorf("missing warning %q in %s", want, logs.String())
		}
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
