//go:build boxlite_runner

package main

import (
	"context"
	"encoding/json"
	"os"
	"strings"
	"testing"
	"time"

	"github.com/boxlite-ai/boxlite/sdks/go"
)

func TestRestoredCodex(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
	defer cancel()
	rt, err := boxlite.NewRest(boxlite.BoxliteRestOptions{
		URL:        os.Getenv("BOXLITE_E2E_URL"),
		Credential: boxlite.NewApiKeyCredential(os.Getenv("BOXLITE_E2E_API_KEY")),
		PathPrefix: os.Getenv("BOXLITE_E2E_PREFIX"),
	})
	if err != nil {
		t.Fatal(err)
	}
	defer rt.Close()
	box, err := rt.Get(ctx, os.Getenv("RESTORED_BOX_ID"))
	if err != nil {
		t.Fatal(err)
	}
	agent, err := box.Agents().Create(ctx, "codex", boxlite.AgentCreateOptions{Cwd: "/workspace"})
	if err != nil {
		t.Fatal(err)
	}
	reopened, err := box.Agents().Get(ctx, agent.ID())
	if err != nil {
		t.Fatal(err)
	}
	if !strings.HasPrefix(agent.ID(), "codex_") || reopened.ID() != agent.ID() || reopened.Implementation() != "codex" {
		t.Fatal("Get returned a different Codex session")
	}
	data, err := os.ReadFile("../../apps/infra/mdeploy/runner-codex/codex.json")
	if err != nil {
		t.Fatal(err)
	}
	var release struct{ Version string }
	if err := json.Unmarshal(data, &release); err != nil {
		t.Fatal(err)
	}
	out, err := box.Command("/opt/boxlite/agents/codex/bin/codex", "--version").Output(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if strings.TrimSpace(string(out)) != "codex-cli "+release.Version {
		t.Fatalf("expected Codex %s, got %q", release.Version, out)
	}
}
