//go:build boxlite_integration

// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"context"
	"fmt"
	"os"
	"testing"
	"time"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
)

func TestManagedOpenCode(t *testing.T) {
	if os.Getenv("BOXLITE_TEST_RUNNER_OPENCODE") != "1" {
		t.Skip("requires a Runner provisioned with managed OpenCode")
	}
	ctx, cancel := context.WithTimeout(t.Context(), 12*time.Minute)
	defer cancel()
	client, err := NewClient(ctx, ClientConfig{HomeDir: t.TempDir()})
	if err != nil {
		t.Fatal(err)
	}
	defer client.Close()
	for _, privileged := range []bool{false, true} {
		t.Run(fmt.Sprintf("privileged=%t", privileged), func(t *testing.T) {
			name := fmt.Sprintf("managed%d", time.Now().UnixNano())
			outbound := true
			_, _, err := client.Create(ctx, dto.CreateBoxDTO{
				Id: name, Image: "debian:bookworm-slim", MemoryQuota: 2, Privileged: privileged,
				Env:        map[string]string{"PATH": "/usr/local/bin:/usr/bin:/bin", "HOME": "/root"},
				Entrypoint: []string{"sleep"}, Cmd: []string{"infinity"}, OutboundEnabled: &outbound,
			})
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() {
				cleanup, stop := context.WithTimeout(context.Background(), time.Minute)
				defer stop()
				if err := client.Destroy(cleanup, name); err != nil {
					t.Error(err)
				}
			})
			for boot := range 2 {
				if boot == 1 {
					if err := client.Stop(ctx, name, false); err != nil {
						t.Fatal(err)
					}
					if _, err := client.Start(ctx, name, nil, nil); err != nil {
						t.Fatal(err)
					}
				}
				box, err := client.GetBox(ctx, name)
				if err != nil {
					t.Fatal(err)
				}
				result, err := box.Exec(ctx, "sh", "-c", `test "$(command -v opencode)" = /opt/boxlite/agents/opencode/opencode &&
! ( : >> /opt/boxlite/agents/opencode/LICENSE )`)
				if err != nil || result.ExitCode != 0 {
					t.Fatalf("expected a read-only managed CLI on boot %d: %v", boot, err)
				}
				if err := PrepareOpenCode(ctx, box); err != nil {
					t.Fatal(err)
				}
				if _, err := box.Agents().Create(ctx, "opencode", boxlite.AgentCreateOptions{}); err != nil {
					t.Fatal(err)
				}
			}
		})
	}
}
