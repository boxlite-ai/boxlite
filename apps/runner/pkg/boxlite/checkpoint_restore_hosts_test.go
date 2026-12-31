// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"archive/tar"
	"bytes"
	"encoding/json"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"

	"github.com/boxlite-ai/runner/pkg/checkpoint"
)

const (
	fullCheckpointFields = `,"format":"full","format_version":1,"memory_checkpoint":{"memory_size_bytes":4096,"state_size_bytes":256,"state_checksum":"sha256:state","memory_checksum":"sparse-sha256:memory"}`
	oldDigest            = "0000000000000000000000000000000000000000000000000000000000000000"
)

func importBind(host, guest string) string {
	return `{"host_path":"` + host + `","guest_path":"` + guest + `","read_only":true,"cloud_volume":false}`
}

// hostedArchive is a source-host export whose Agent paths exist only there.
func hostedArchive(t *testing.T, kind, volumes string) *checkpoint.DownloadedArchive {
	t.Helper()
	return hostedArchiveWithMounts(t, kind, volumes, "")
}

// hostedArchiveWithMounts also writes the typed `mounts` of a version 7 export
// inside box_options. An empty mounts string omits the key.
func hostedArchiveWithMounts(t *testing.T, kind, volumes, mounts string) *checkpoint.DownloadedArchive {
	t.Helper()
	fields := `,"version":3`
	var size *int64
	if kind == checkpoint.KindFull {
		fields, size = fullCheckpointFields, new(int64)
		*size = 4096
	}
	options := `{"env":[["APP_MODE","captured"]],"rootfs":{"Image":"alpine:old"},"volumes":` + volumes
	if mounts != "" {
		options += `,"mounts":` + mounts
	}
	manifest := `{"image":"alpine:old"` + fields + `,"box_options":` + options + `}}`
	var archive bytes.Buffer
	writer := tar.NewWriter(&archive)
	if err := writer.WriteHeader(&tar.Header{Name: "manifest.json", Mode: 0600, Size: int64(len(manifest))}); err != nil {
		t.Fatal(err)
	}
	if _, err := writer.Write([]byte(manifest)); err != nil {
		t.Fatal(err)
	}
	if err := writer.Close(); err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(t.TempDir(), "source.boxlite")
	if err := os.WriteFile(path, archive.Bytes(), 0600); err != nil {
		t.Fatal(err)
	}
	return &checkpoint.DownloadedArchive{Path: path, Artifact: checkpoint.Artifact{
		Reference: checkpoint.Reference{Kind: kind}, PinnedImage: "alpine@sha256:" + strings.Repeat("a", 64), MemorySizeBytes: size,
	}}
}

func importedVolumes(t *testing.T, path string) []map[string]any {
	t.Helper()
	file, err := os.Open(path)
	if err != nil {
		t.Fatal(err)
	}
	defer file.Close()
	reader, closeReader, err := checkpointArchiveReader(file)
	if err != nil {
		t.Fatal(err)
	}
	defer closeReader()
	_, manifest, err := readCheckpointManifest(reader)
	if err != nil {
		t.Fatal(err)
	}
	var parsed struct {
		Options struct {
			Volumes []map[string]any `json:"volumes"`
		} `json:"box_options"`
	}
	if err := json.Unmarshal(manifest, &parsed); err != nil {
		t.Fatal(err)
	}
	return parsed.Options.Volumes
}

func TestCheckpointImportRewritesSourceHostAgentPaths(t *testing.T) {
	env := map[string]string{"BOXLITE_BOX_ID": "target"}
	for _, kind := range []string{checkpoint.KindDisk, checkpoint.KindFull} {
		for layout, volumes := range map[string]func(root string) string{
			"bundle": func(string) string {
				return `[` + importBind("/opt/boxlite/agents/.bundles/"+oldDigest, agentTarget) + `]`
			},
			"split": func(root string) string {
				return `[` + importBind(filepath.Join(root, openCodeTarget, "2.2.2/linux-amd64"), openCodeTarget) + `,` + importBind(filepath.Join(root, codexTarget, "0.177.4/linux-amd64-"+oldDigest), codexTarget) + `]`
			},
		} {
			t.Run(kind+"/"+layout, func(t *testing.T) {
				client := &Client{testAgentRoot: t.TempDir()}
				present := t.TempDir()
				source := hostedArchive(t, kind, volumes(client.testAgentRoot))
				if _, err := client.checkpointImportArchive(source, env); err == nil {
					t.Fatal("restored onto a Runner without an Agent installation")
				}
				installOpenCodeFixture(t, client.testAgentRoot)
				if layout == "split" {
					installMigrationCodex(t, client.testAgentRoot)
				}
				output, err := client.checkpointImportArchive(source, env)
				if err != nil {
					t.Fatal(err)
				}
				plan, err := client.planAgentMounts(nil)
				if err != nil {
					t.Fatal(err)
				}
				want := []map[string]any{{"host_path": plan.source, "guest_path": agentTarget, "read_only": true, "cloud_volume": false}}
				if kind == checkpoint.KindFull && layout == "split" {
					want = nil
					for _, guest := range []string{openCodeTarget, codexTarget} {
						want = append(want, map[string]any{"host_path": filepath.Join(client.testAgentRoot, guest), "guest_path": guest, "read_only": true, "cloud_volume": false})
					}
				}
				if binds := importedVolumes(t, output); !reflect.DeepEqual(binds, want) {
					t.Fatalf("got exports %v, want %v", binds, want)
				}
				replayed, err := client.checkpointImportArchive(&checkpoint.DownloadedArchive{Path: output, Artifact: source.Artifact}, env)
				if err != nil {
					t.Fatalf("rewritten archive is not importable again: %v", err)
				}
				if replay := importedVolumes(t, replayed); !reflect.DeepEqual(replay, want) {
					t.Fatalf("second rewrite changed the bind: %v", replay)
				}
				if layout != "split" {
					return
				}
				// The user export between the two tools must keep its saved slot.
				user := map[string]any{"host_path": present, "guest_path": "/workspace", "read_only": false}
				raw, _ := json.Marshal(user)
				mixed := hostedArchive(t, kind, strings.Replace(volumes(client.testAgentRoot), `},{`, `},`+string(raw)+`,{`, 1))
				mixedOut, err := client.checkpointImportArchive(mixed, env)
				if err != nil {
					t.Fatal(err)
				}
				want = append([]map[string]any{want[0], user}, want[1:]...)
				if binds := importedVolumes(t, mixedOut); !reflect.DeepEqual(binds, want) {
					t.Fatalf("split layout with a user volume was not preserved: %v", binds)
				}
			})
		}
	}
}

func TestCheckpointImportSplitLayoutRequiresBothTools(t *testing.T) {
	client := &Client{testAgentRoot: t.TempDir()}
	installOpenCodeFixture(t, client.testAgentRoot)
	split := `[` + importBind(filepath.Join(client.testAgentRoot, openCodeTarget, "2.2.2/linux-amd64"), openCodeTarget) + `,` + importBind(filepath.Join(client.testAgentRoot, codexTarget, "0.177.4/linux-amd64-"+oldDigest), codexTarget) + `]`
	if _, err := client.checkpointImportArchive(hostedArchive(t, checkpoint.KindDisk, split), map[string]string{"BOXLITE_BOX_ID": "target"}); err == nil || !strings.Contains(err.Error(), "Codex") {
		t.Fatalf("accepted a split layout without a destination Codex installation: %v", err)
	}
}

func TestCheckpointImportRejectsMissingLocalMountsBeforeNativeRestore(t *testing.T) {
	env := map[string]string{"BOXLITE_BOX_ID": "target"}
	present := t.TempDir()
	link, dangling := filepath.Join(t.TempDir(), "link"), filepath.Join(t.TempDir(), "dangling")
	if err := os.Symlink(present, link); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(filepath.Join(present, "gone"), dangling); err != nil {
		t.Fatal(err)
	}
	for name, tc := range map[string]struct {
		volumes string
		reject  bool
	}{
		"missing read-only source":        {`[{"host_path":"/old-host/share","guest_path":"/share","read_only":true}]`, true},
		"missing read-only cloud marker":  {`[{"host_path":"/old-host/share","guest_path":"/share","read_only":true,"cloud_volume":null}]`, true},
		"missing agent-adjacent source":   {`[` + importBind("/old-host/share", "/share") + `]`, true},
		"dangling symlink source":         {`[{"host_path":"` + dangling + `","guest_path":"/share","read_only":true}]`, true},
		"symlinked source":                {`[{"host_path":"` + link + `","guest_path":"/share","read_only":true}]`, false},
		"present read-only source":        {`[{"host_path":"` + present + `","guest_path":"/share","read_only":true}]`, false},
		"cloud source is not local":       {`[{"host_path":"/old-host/volumes/vol","guest_path":"/data","read_only":true,"cloud_volume":true}]`, false},
		"missing writable source":         {`[{"host_path":"/old-host/workspace","guest_path":"/share","read_only":false}]`, true},
		"managed source has no host path": {`[{"managed_volume":"vol","guest_path":"/data"}]`, false},
	} {
		t.Run(name, func(t *testing.T) {
			source := hostedArchive(t, checkpoint.KindDisk, tc.volumes)
			output, err := (&Client{}).checkpointImportArchive(source, env)
			if !tc.reject {
				if err != nil {
					t.Fatalf("rejected an available mount: %v", err)
				}
				if _, err := os.Stat(output); err != nil {
					t.Fatalf("unexpected output %q: %v", output, err)
				}
				return
			}
			if err == nil || !strings.Contains(err.Error(), "/share") || strings.Contains(err.Error(), "old-host") || strings.Contains(err.Error(), dangling) || output != "" {
				t.Fatalf("missing mount reached native restore or leaked its host path: %q %v", output, err)
			}
			files, err := filepath.Glob(filepath.Join(filepath.Dir(source.Path), "import-*.tar"))
			if err != nil || len(files) != 0 {
				t.Fatalf("prepared an import copy for an unavailable mount: %v %v", files, err)
			}
		})
	}
}

// Typed mounts share the preflight: a missing bind source stops before the
// import copy exists, and a retry after the source appears succeeds.
func TestCheckpointImportValidatesTypedBindsBeforeNativeRestore(t *testing.T) {
	env := map[string]string{"BOXLITE_BOX_ID": "target"}
	present := t.TempDir()
	for name, tc := range map[string]struct {
		volumes, mounts string
		reject          bool
	}{
		"missing typed bind":            {"[]", `[{"type":"bind","source":"/old-host/share","target":"/share"}]`, true},
		"missing writable typed bind":   {"[]", `[{"type":"bind","source":"/old-host/share","target":"/share","read_only":false}]`, true},
		"present typed bind":            {"[]", `[{"type":"bind","source":"` + present + `","target":"/share"}]`, false},
		"typed bind without source":     {"[]", `[{"type":"bind","target":"/share"}]`, true},
		"managed typed volume":          {"[]", `[{"type":"volume","source":"vol","target":"/data"}]`, false},
		"present legacy, missing typed": {`[{"host_path":"` + present + `","guest_path":"/data"}]`, `[{"type":"bind","source":"/old-host/share","target":"/share"}]`, true},
		"missing legacy, present typed": {`[{"host_path":"/old-host/share","guest_path":"/data"}]`, `[{"type":"bind","source":"` + present + `","target":"/share"}]`, true},
	} {
		t.Run(name, func(t *testing.T) {
			archive := hostedArchiveWithMounts(t, checkpoint.KindDisk, tc.volumes, tc.mounts)
			output, err := (&Client{}).checkpointImportArchive(archive, env)
			if !tc.reject {
				if err != nil {
					t.Fatalf("rejected an available mount: %v", err)
				}
				return
			}
			if err == nil || (!strings.Contains(err.Error(), "/share") && !strings.Contains(err.Error(), "/data")) ||
				strings.Contains(err.Error(), "old-host") || output != "" {
				t.Fatalf("missing mount reached native restore or leaked its host path: %q %v", output, err)
			}
			files, err := filepath.Glob(filepath.Join(filepath.Dir(archive.Path), "import-*.tar"))
			if err != nil || len(files) != 0 {
				t.Fatalf("prepared an import copy for an unavailable mount: %v %v", files, err)
			}
		})
	}
}

func TestCheckpointImportRetryAfterTypedBindAppears(t *testing.T) {
	env := map[string]string{"BOXLITE_BOX_ID": "target"}
	root := t.TempDir()
	source := filepath.Join(root, "share")
	mounts := `[{"type":"bind","source":"` + source + `","target":"/share","read_only":false}]`
	archive := hostedArchiveWithMounts(t, checkpoint.KindDisk, "[]", mounts)
	if output, err := (&Client{}).checkpointImportArchive(archive, env); err == nil || output != "" {
		t.Fatalf("accepted an absent bind: %q %v", output, err)
	}
	if err := os.Mkdir(source, 0700); err != nil {
		t.Fatal(err)
	}
	output, err := (&Client{}).checkpointImportArchive(archive, env)
	if err != nil {
		t.Fatalf("retry after the source appeared failed: %v", err)
	}
	defer os.Remove(output)
	if _, err := os.Stat(output); err != nil {
		t.Fatalf("retry produced no import copy: %v", err)
	}
	if matches, err := filepath.Glob(filepath.Join(filepath.Dir(archive.Path), "import-*.tar")); err != nil || len(matches) != 1 || matches[0] != output {
		t.Fatalf("retry produced unexpected import copies %v: %v", matches, err)
	}
}
