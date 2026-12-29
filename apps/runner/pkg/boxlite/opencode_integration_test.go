//go:build boxlite_integration

// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
)

// Check the read-only bind and writable volume on restart and after disk transfer.
func TestManagedAgentMountsVM(t *testing.T) {
	t.Run("direct", func(t *testing.T) { checkAgentTransfer(t, false) })
	t.Run("legacy bundle", func(t *testing.T) { checkAgentTransfer(t, true) })
}

func checkAgentTransfer(t *testing.T, legacy bool) {
	must := func(err error) {
		t.Helper()
		if err != nil {
			t.Fatal(err)
		}
	}
	root, err := filepath.EvalSymlinks(t.TempDir())
	must(err)
	installOpenCodeFixture(t, root)
	writeAgentFixture(t, filepath.Join(root, codexTarget), "bin/codex")
	ctx, cancel := context.WithTimeout(t.Context(), 3*time.Minute)
	defer cancel()
	cfg := ClientConfig{HomeDir: t.TempDir()}
	image := "debian:bookworm-slim"
	if registry := os.Getenv("BOXLITE_TEST_REGISTRY"); registry != "" {
		cfg.InsecureRegistries = []string{registry}
		image = registry + "/library/" + image
	}
	client, err := NewClient(ctx, cfg)
	must(err)
	defer client.Close()
	client.testAgentRoot = root
	mounts, err := client.planAgentMounts(nil)
	must(err)
	box, err := client.runtime.Create(ctx, image, boxlite.WithAutoRemove(false),
		mounts.bind(),
		boxlite.WithBindMount(t.TempDir(), "/data"),
		boxlite.WithEntrypoint("sleep"), boxlite.WithCmd("infinity"))
	must(err)
	defer box.Close()
	id := box.ID()
	defer func() {
		if id != "" {
			must(client.runtime.ForceRemove(ctx, id))
		}
	}()
	for boot := range 3 {
		if boot == 1 {
			must(box.Stop(ctx))
			box, err = client.runtime.Get(ctx, id)
			must(err)
			defer box.Close()
		}
		if boot == 2 {
			must(box.Stop(ctx))
			archive, err := box.Export(ctx, t.TempDir())
			must(err)
			must(client.runtime.ForceRemove(ctx, id))
			id = ""
			must(os.RemoveAll(mounts.source))
			installOpenCodeFixture(t, root)
			writeAgentFixture(t, filepath.Join(root, codexTarget), "bin/codex")
			must(os.WriteFile(filepath.Join(root, codexTarget, "NOTICE"), []byte("destination"), 0644))
			if legacy {
				// Represent the source host's saved path without writing to the test host's /opt.
				archive, err = prepareImportArchive(archive, func(data []byte) ([]byte, error) {
					source, _ := json.Marshal(mounts.source)
					bundle, _ := json.Marshal(agentTarget + "/.bundles/" + strings.Repeat("a", 64))
					if bytes.Count(data, source) != 1 {
						return nil, fmt.Errorf("expected one source bind in exported manifest")
					}
					return bytes.Replace(data, source, bundle, 1), nil
				})
				must(err)
			}
			must(client.ImportBox(ctx, "restored-agents", archive))
			box, err = client.runtime.Get(ctx, "restored-agents")
			must(err)
			defer box.Close()
			id = box.ID()
		}
		must(box.Start(ctx))
		result, err := box.Exec(ctx, "sh", "-ec", `awk '$5 ~ /^\/opt\/boxlite\/agents(\/|$)/ { n++; if ($5 == "/opt/boxlite/agents" && $6 ~ /^ro,/) ok=1 } END { exit !(n == 1 && ok) }' /proc/self/mountinfo || { echo "expected one read-only agents mount" >&2; exit 3; }
if [ "$1" = 2 ]; then
  test "$(cat /opt/boxlite/agents/codex/NOTICE)" = destination
  test "$(cat /data/probe)" = writable
fi
echo writable > /data/probe
test "$(cat /data/probe)" = writable
for agent in codex opencode; do
  dir=/opt/boxlite/agents/$agent
  cli=$agent
  if [ "$agent" = codex ]; then cli=bin/codex; fi
  test -x "$dir/$cli" || exit 1
  if touch "$dir/write-test"; then exit 2; fi
done`, "sh", fmt.Sprint(boot))
		must(err)
		if result.ExitCode != 0 {
			t.Fatalf("boot %d: managed mount check failed: %s", boot, result.Stderr)
		}
	}
}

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
					if _, err := client.Start(ctx, name, dto.StartBoxOptions{}); err != nil {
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
