// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"context"
	"encoding/json"
	"os"
	"strings"
	"testing"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
)

func TestManagedTransferAfterSourceDeletion(t *testing.T) {
	plan := func(root string) agentMounts {
		installOpenCodeFixture(t, root)
		m, err := (&Client{testAgentRoot: root}).planAgentMounts(nil)
		if err != nil {
			t.Fatal(err)
		}
		return m
	}
	source := t.TempDir()
	a := plan(source)
	destination := t.TempDir()
	installOpenCodeFixture(t, destination)
	manifest := map[string]any{"box_options": map[string]any{"advanced": map[string]bool{"managed_agents": a.managed}}}
	data, err := json.Marshal(manifest)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.RemoveAll(source); err != nil {
		t.Fatal(err)
	}
	out, err := checkpointImportManifest(data, "alpine@sha256:"+strings.Repeat("a", 64), map[string]string{"BOXLITE_BOX_ID": "B7"})
	if err != nil {
		t.Fatal(err)
	}
	var restored struct {
		Options struct {
			Advanced struct {
				Managed bool `json:"managed_agents"`
			} `json:"advanced"`
			Volumes []struct {
				Host string `json:"host_path"`
			} `json:"volumes"`
		} `json:"box_options"`
	}
	if err := json.Unmarshal(out, &restored); err != nil {
		t.Fatal(err)
	}
	if !restored.Options.Advanced.Managed || len(restored.Options.Volumes) != 0 {
		t.Fatalf("lost intent or persisted a bind: %s", out)
	}
	if b, err := (&Client{testAgentRoot: destination}).planAgentMounts(nil); err != nil || !b.managed {
		t.Fatalf("destination unavailable: %v", err)
	}
}

type verifiedService struct {
	serviceBox
	verified bool
}

func (b verifiedService) RunnerAgentMount() (bool, bool) { return true, b.verified }

func TestManagedCodexAfterNativeIDChange(t *testing.T) {
	box := serviceBox{id: "native-A", exec: func(context.Context, string, ...string) (*sdk.ExecResult, error) {
		return &sdk.ExecResult{Stdout: "live"}, nil
	}}
	guest := verifiedService{box, true}
	if err := prepareCodex(t.Context(), guest); err != nil {
		t.Fatal(err)
	}
	guest.id = "native-B"
	if err := prepareCodex(t.Context(), guest); err != nil {
		t.Fatalf("local service after native ID change: %v", err)
	}
	guest.verified = false
	if err := prepareCodex(t.Context(), guest); !sdk.IsInvalidState(err) {
		t.Fatalf("invalidated boot allowed: %v", err)
	}
}
