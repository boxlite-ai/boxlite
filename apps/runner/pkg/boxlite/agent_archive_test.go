// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"bytes"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestLegacyAgentArchiveScope(t *testing.T) {
	hash := strings.Repeat("a", 64)
	legacy := `{"box_options":{"volumes":[{"host_path":"/opt/boxlite/agents/.bundles/` + hash + `","guest_path":"/opt/boxlite/agents","read_only":true}]}}`
	client := &Client{testAgentRoot: t.TempDir()}
	if _, err := client.rebindAgentBundle([]byte(legacy)); err == nil {
		t.Fatal("missing destination installation accepted")
	}
	root := filepath.Join(client.testAgentRoot, agentTarget)
	if err := os.MkdirAll(root, 0755); err != nil {
		t.Fatal(err)
	}
	if _, err := client.rebindAgentBundle([]byte(legacy)); err == nil {
		t.Fatal("empty installation accepted")
	}
	path := legacyAgentArchive(t, client.testAgentRoot)
	for name, input := range map[string]string{
		"no agents":   `{"box_options":{"volumes":[]}}`,
		"direct":      strings.Replace(legacy, "/.bundles/"+hash, "", 1),
		"short":       strings.Replace(legacy, hash, hash[1:], 1),
		"uppercase":   strings.Replace(legacy, hash, strings.ToUpper(hash), 1),
		"traversal":   strings.Replace(legacy, hash, "../"+hash, 1),
		"nested":      strings.Replace(legacy, hash, hash+"/bin", 1),
		"writable":    strings.Replace(legacy, "true", "false", 1),
		"user target": strings.Replace(legacy, `"guest_path":"/opt/boxlite/agents"`, `"guest_path":"/workspace"`, 1),
		"managed":     strings.Replace(legacy, "true", `true,"managed_volume":"id"`, 1),
		"cloud":       strings.Replace(legacy, "true", `true,"cloud_volume":true`, 1),
		"subpath":     strings.Replace(legacy, "true", `true,"sub_path":"dir"`, 1),
	} {
		got, err := client.rebindAgentBundle([]byte(input))
		if err != nil || string(got) != input {
			t.Errorf("%s changed: %s (%v)", name, got, err)
		}
	}
	before, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	adapted, err := prepareImportArchive(path, client.rebindAgentBundle)
	if err != nil {
		t.Fatal(err)
	}
	again, err := prepareImportArchive(adapted, client.rebindAgentBundle)
	if err != nil || again != adapted || adapted == path {
		t.Fatalf("expected exactly one rewrite: %q %q %v", adapted, again, err)
	}
	if after, err := os.ReadFile(path); err != nil || !bytes.Equal(before, after) {
		t.Fatal("changed source archive")
	}
}

func TestLegacyAgentArchiveRejectsMalformedManifest(t *testing.T) {
	client := &Client{testAgentRoot: t.TempDir()}
	for name, input := range map[string]string{
		"truncated":   `{"box_options":{"volumes":[{"host_path":"/opt/boxlite/agents/.bundles/`,
		"bad options": `{"box_options":[".bundles/"]}`,
		"bad volumes": `{"box_options":{"volumes":{"host_path":".bundles/"}}}`,
	} {
		t.Run(name, func(t *testing.T) {
			if data, err := client.rebindAgentBundle([]byte(input)); err == nil || data != nil {
				t.Fatalf("malformed manifest produced %q, error %v", data, err)
			}
		})
	}
}
