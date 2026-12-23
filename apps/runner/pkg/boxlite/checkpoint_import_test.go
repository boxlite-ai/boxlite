// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"archive/tar"
	"bytes"
	"encoding/json"
	"errors"
	"io"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/boxlite-ai/runner/pkg/checkpoint"
	"github.com/klauspost/compress/zstd"
	"golang.org/x/sys/unix"
)

func TestCheckpointImportManifestReplacesOnlyCloudIdentity(t *testing.T) {
	source := []byte(`{"version":6,"image":"example/app:old","container_disk_checksum":"original","future":"keep","box_options":{"rootfs":{"Image":"example/app:old"},"cpus":1.5,"env":[["APP_MODE","captured"],["BOXLITE_BOX_ID","source"],["BOXLITE_TRACEPARENT","old"]]}}`)
	image := "example/app:old@sha256:" + strings.Repeat("a", 64)
	env := map[string]string{"BOXLITE_BOX_ID": "target", "BOXLITE_ORGANIZATION_ID": "org"}
	var client Client
	artifact := checkpoint.Artifact{PinnedImage: image}
	data, err := client.checkpointImportManifest(source, artifact, env)
	if err != nil {
		t.Fatal(err)
	}
	var manifest struct {
		Version  int    `json:"version"`
		Image    string `json:"image"`
		Checksum string `json:"container_disk_checksum"`
		Future   string `json:"future"`
		Options  struct {
			CPUs   float64           `json:"cpus"`
			Env    [][2]string       `json:"env"`
			Rootfs map[string]string `json:"rootfs"`
		} `json:"box_options"`
	}
	if err := json.Unmarshal(data, &manifest); err != nil {
		t.Fatal(err)
	}
	if manifest.Image != "example/app@sha256:"+strings.Repeat("a", 64) || manifest.Options.Rootfs["Image"] != manifest.Image || manifest.Version != 6 || manifest.Checksum != "original" || manifest.Future != "keep" || manifest.Options.CPUs != 1.5 {
		t.Fatalf("unrelated archive settings changed: %s", data)
	}
	variables := map[string]string{}
	for _, pair := range manifest.Options.Env {
		variables[pair[0]] = pair[1]
	}
	if len(variables) != 3 || variables["APP_MODE"] != "captured" || variables["BOXLITE_BOX_ID"] != "target" || variables["BOXLITE_ORGANIZATION_ID"] != "org" {
		t.Fatalf("source identity survived: %#v", variables)
	}
	for _, candidate := range []map[string]string{{}, {"BOXLITE_BOX_ID": "target", "USER_CONFIG": "override"}, {"BOXLITE_BOX_ID": "target\x00invalid"}} {
		if _, err := client.checkpointImportManifest(source, artifact, candidate); err == nil {
			t.Fatal("invalid platform environment accepted")
		}
	}
	for _, data := range [][]byte{[]byte("{"), []byte(`{"box_options":null}`), []byte(`{"box_options":{"env":false}}`)} {
		if _, err := client.checkpointImportManifest(data, artifact, env); err == nil {
			t.Fatal("uneditable manifest accepted")
		}
	}
	if _, err := client.checkpointImportManifest(source, checkpoint.Artifact{PinnedImage: "example/app:moved"}, env); err == nil {
		t.Fatal("mutable image accepted")
	}
}

func installMigrationCodex(t *testing.T, root string) {
	t.Helper()
	writeAgentFixture(t, filepath.Join(root, codexTarget), "bin/codex")
}

func TestMigrationRejectsArchiveCredentials(t *testing.T) {
	artifact := checkpoint.Artifact{PinnedImage: "alpine@sha256:" + strings.Repeat("e", 64), SourceNativeID: "native"}
	env := map[string]string{"BOXLITE_BOX_ID": "box"}
	raw := []byte(`{"box_options":{"secrets":[{"name":"token","value":"injected"}]}}`)
	if _, err := (&Client{}).checkpointImportManifest(raw, artifact, env); err == nil {
		t.Fatal("accepted a secret value from the migration archive")
	}
}

func TestMigrationAgentMount(t *testing.T) {
	client := &Client{testAgentRoot: t.TempDir()}
	env := map[string]string{"BOXLITE_BOX_ID": "target"}
	artifact := checkpoint.Artifact{SourceNativeID: "source", PinnedImage: "alpine@sha256:" + strings.Repeat("a", 64)}
	old := filepath.Join(client.testAgentRoot, agentTarget, ".bundles", strings.Repeat("b", 64))
	bind := func(host, guest string) string {
		return `{"host_path":"` + host + `","guest_path":"` + guest + `","read_only":true,"cloud_volume":false}`
	}
	mount := bind(old, agentTarget)
	manifest := func(volumes, mounts string) []byte {
		return []byte(`{"box_options":{"volumes":` + volumes + `,"mounts":` + mounts + `}}`)
	}
	data := manifest("["+mount+"]", "[]")
	t.Run("unprovisioned destination", func(t *testing.T) {
		if _, err := client.checkpointImportManifest(data, artifact, env); err == nil {
			t.Fatal("accepted migration without a destination Agent installation")
		}
	})
	installOpenCodeFixture(t, client.testAgentRoot)
	t.Run("missing Codex", func(t *testing.T) {
		if err := client.CheckMigrationAgents(); err == nil {
			t.Fatal("target probe accepted an incomplete Agent installation")
		}
		if _, err := client.checkpointImportManifest(data, artifact, env); err == nil {
			t.Fatal("accepted an incomplete destination Agent installation")
		}
	})
	installMigrationCodex(t, client.testAgentRoot)
	codexDir := filepath.Join(client.testAgentRoot, codexTarget, "0.177.4/linux-amd64-"+strings.Repeat("c", 64))
	openCodeDir := filepath.Join(client.testAgentRoot, openCodeTarget, "2.2.2/linux-amd64")
	codex, openCode := bind(codexDir, codexTarget), bind(openCodeDir, openCodeTarget)
	pair := func(a, b string) []byte { return manifest("["+a+","+b+"]", "[]") }
	split := pair(codex, openCode)
	t.Run("migration requires the destination directory", func(t *testing.T) {
		if err := client.CheckMigrationAgents(); err != nil {
			t.Fatalf("target probe rejected installed tools: %v", err)
		}
		plan, err := client.planAgentMounts(nil)
		if err != nil {
			t.Fatal(err)
		}
		direct := manifest("["+bind(plan.source, agentTarget)+"]", "[]")
		for _, input := range [][]byte{direct, data, split, pair(openCode, codex)} {
			out, err := client.checkpointImportManifest(input, artifact, env)
			if err != nil {
				t.Fatal(err)
			}
			var parsed struct {
				Options struct {
					Volumes []struct {
						Host     string `json:"host_path"`
						Guest    string `json:"guest_path"`
						ReadOnly bool   `json:"read_only"`
					} `json:"volumes"`
				} `json:"box_options"`
			}
			if err := json.Unmarshal(out, &parsed); err != nil {
				t.Fatal(err)
			}
			v := parsed.Options.Volumes
			if len(v) != 1 || v[0].Host != plan.source || v[0].Guest != agentTarget || !v[0].ReadOnly {
				t.Fatalf("got %+v, want read-only mount from %s", v, plan.source)
			}
		}
	})
	t.Run("full migration preserves both export positions", func(t *testing.T) {
		rec := artifact
		rec.Kind = checkpoint.KindFull
		out, err := client.checkpointImportManifest(pair(openCode, codex), rec, env)
		if err != nil {
			t.Fatal(err)
		}
		var parsed struct {
			Options struct {
				Volumes []migrationBind `json:"volumes"`
			} `json:"box_options"`
		}
		if err := json.Unmarshal(out, &parsed); err != nil {
			t.Fatal(err)
		}
		if len(parsed.Options.Volumes) != 2 {
			t.Fatalf("expected two saved exports, got %v", parsed.Options.Volumes)
		}
		for i, guest := range []string{openCodeTarget, codexTarget} {
			v := parsed.Options.Volumes[i]
			if v.Host != filepath.Join(client.testAgentRoot, guest) || v.Guest != guest || !v.ReadOnly {
				t.Fatalf("uservol%d changed: %+v", i, v)
			}
		}
	})
	t.Run("ordinary checkpoint rebinds the split pair before validation", func(t *testing.T) {
		rec := artifact
		rec.SourceNativeID = ""
		out, err := client.checkpointImportManifest(split, rec, env)
		if err != nil || !bytes.Contains(out, []byte(`"host_path":"`+filepath.Join(client.testAgentRoot, agentTarget)+`"`)) || bytes.Contains(out, []byte(codexDir)) || bytes.Contains(out, []byte(openCodeDir)) {
			t.Fatalf("expected destination Agent mount: %s, %v", out, err)
		}
	})
	for name, input := range map[string][]byte{
		"writable direct":   bytes.Replace(manifest("["+bind(filepath.Join(client.testAgentRoot, agentTarget), agentTarget)+"]", "[]"), []byte("true"), []byte("false"), 1),
		"only Codex":        manifest("["+codex+"]", "[]"),
		"duplicate tool":    pair(openCode, openCode),
		"mixed layouts":     pair(mount, openCode),
		"crossed guests":    pair(bind(codexDir, openCodeTarget), bind(openCodeDir, codexTarget)),
		"other version":     pair(codex, strings.Replace(openCode, "2.2.2", "2.2.3", 1)),
		"invalid digest":    pair(strings.Replace(codex, "amd64-c", "amd64-Z", 1), openCode),
		"path traversal":    pair(codex, strings.Replace(openCode, "/2.2.2/", "/../opencode/2.2.2/", 1)),
		"writable tool":     pair(codex, strings.Replace(openCode, "true", "false", 1)),
		"cloud tool":        pair(strings.Replace(codex, "false", "true", 1), openCode),
		"null cloud marker": pair(codex, strings.Replace(openCode, "false", "null", 1)),
		"extra field":       pair(codex, strings.Replace(openCode, "}", `,"sub_path":"foo"}`, 1)),
		"extra volume":      manifest("["+openCode+","+codex+","+mount+"]", "[]"),
		"writable":          bytes.Replace(data, []byte("true"), []byte("false"), 1),
		"user bind":         bytes.Replace(data, []byte(old), []byte("/private"), 1),
		"wrong guest":       bytes.Replace(data, []byte(`"guest_path":"/opt/boxlite/agents"`), []byte(`"guest_path":"/data"`), 1),
		"cloud":             bytes.Replace(data, []byte("false"), []byte("true"), 1),
		"managed":           bytes.Replace(data, []byte(`"cloud_volume":false`), []byte(`"managed_volume":"vol"`), 1),
		"subpath":           bytes.Replace(data, []byte(`"cloud_volume":false`), []byte(`"sub_path":"other"`), 1),
		"multiple":          manifest("["+mount+","+mount+"]", "[]"),
		"typed bind":        manifest("[]", `[{"type":"bind","source":"/private","target":"/data"}]`),
		"bad mounts":        manifest("[]", `{}`),
	} {
		t.Run(name, func(t *testing.T) {
			if _, err := client.checkpointImportManifest(input, artifact, env); err == nil {
				t.Fatal("accepted unsupported migration mount")
			}
		})
	}
}

func TestCheckpointImportCopiesTheOriginalTarTail(t *testing.T) {
	const memory = `{"memory_size_bytes":4096,"engine":"native","platform":"linux-x86_64-kvm","container_id":"container","state_checksum":"sha256:state","state_size_bytes":256,"memory_checksum":"sparse-sha256:memory","guest_rootfs_checksum":"sha256:guest"}`
	for _, compressed := range []bool{false, true} {
		t.Run(map[bool]string{false: "tar", true: "zstd"}[compressed], func(t *testing.T) {
			var original bytes.Buffer
			writer := tar.NewWriter(&original)
			manifest := []byte(`{"format":"full","format_version":1,"image":"alpine:old","box_options":{"env":[],"rootfs":{"Image":"alpine:old"}},"memory_checkpoint":` + memory + `}`)
			if err := writer.WriteHeader(&tar.Header{Name: "manifest.json", Mode: 0600, Size: int64(len(manifest))}); err != nil {
				t.Fatal(err)
			}
			if _, err := writer.Write(manifest); err != nil {
				t.Fatal(err)
			}
			for _, name := range []string{"disk.qcow2", "state", "memory", "guest-rootfs.ext4"} {
				if err := writer.WriteHeader(&tar.Header{Name: name, Mode: 0600, Size: int64(len(name))}); err != nil {
					t.Fatal(err)
				}
				if _, err := writer.Write([]byte(name)); err != nil {
					t.Fatal(err)
				}
			}
			if err := writer.Close(); err != nil {
				t.Fatal(err)
			}
			tail := append([]byte(nil), original.Bytes()[1024:]...)
			data := original.Bytes()
			if compressed {
				encoder, err := zstd.NewWriter(nil)
				if err != nil {
					t.Fatal(err)
				}
				data = encoder.EncodeAll(data, nil)
				encoder.Close()
			}
			path := filepath.Join(t.TempDir(), "source.boxlite")
			if err := os.WriteFile(path, data, 0600); err != nil {
				t.Fatal(err)
			}
			size, err := readExportedCheckpointMemorySizeBytes(filepath.Dir(path), path)
			if err != nil || size == nil || *size != 4096 {
				t.Fatalf("memory size: %v %v", size, err)
			}
			source := &checkpoint.DownloadedArchive{Path: path, Artifact: checkpoint.Artifact{
				Reference:       checkpoint.Reference{Kind: checkpoint.KindFull},
				PinnedImage:     "alpine@sha256:" + strings.Repeat("a", 64),
				MemorySizeBytes: size,
			}}
			adapted, err := (&Client{}).checkpointImportArchive(source, map[string]string{"BOXLITE_BOX_ID": "target"})
			if err != nil {
				t.Fatal(err)
			}
			file, err := os.Open(adapted)
			if err != nil {
				t.Fatal(err)
			}
			defer file.Close()
			reader := tar.NewReader(file)
			header, err := reader.Next()
			if err != nil || header.Name != "manifest.json" {
				t.Fatalf("adapted manifest: %#v %v", header, err)
			}
			var adaptedManifest map[string]json.RawMessage
			if err := json.NewDecoder(reader).Decode(&adaptedManifest); err != nil {
				t.Fatal(err)
			}
			if string(adaptedManifest["format"]) != `"full"` || string(adaptedManifest["format_version"]) != "1" || string(adaptedManifest["memory_checkpoint"]) != memory {
				t.Fatalf("adapted manifest lost format or memory metadata: %v", adaptedManifest)
			}
			if _, err := file.Seek(512+(header.Size+511)/512*512, io.SeekStart); err != nil {
				t.Fatal(err)
			}
			copied, err := io.ReadAll(file)
			if err != nil {
				t.Fatal(err)
			}
			if !bytes.Equal(copied, tail) {
				t.Fatal("disk or memory tar bytes were re-encoded")
			}
			retained, err := os.ReadFile(path)
			if err != nil || !bytes.Equal(retained, data) {
				t.Fatal("source archive changed")
			}
		})
	}
}

func TestCheckpointImportPreservesCPUIdentityMetadata(t *testing.T) {
	const (
		withCPUModel  = "Intel(R) Xeon(R) Platinum 8375C CPU @ 2.90GHz"
		withCPUFP     = "v1:x86_64:GenuineIntel:f6m106s6:3ab310024e7909bf"
		memoryWithCPU = `{"memory_size_bytes":4096,"engine":"native","platform":"linux-x86_64-kvm","container_id":"container","state_checksum":"sha256:state","state_size_bytes":256,"memory_checksum":"sparse-sha256:memory","guest_rootfs_checksum":"sha256:guest","cpu_model":"` + withCPUModel + `","cpu_fingerprint":"` + withCPUFP + `"}`
		memoryLegacy  = `{"memory_size_bytes":4096,"engine":"native","platform":"linux-x86_64-kvm","container_id":"container","state_checksum":"sha256:state","state_size_bytes":256,"memory_checksum":"sparse-sha256:memory","guest_rootfs_checksum":"sha256:guest"}`
	)
	for _, tc := range []struct {
		name      string
		memory    string
		wantModel string
		wantFP    string
	}{
		{"preserves cpu_model and cpu_fingerprint", memoryWithCPU, withCPUModel, withCPUFP},
		{"legacy archive without cpu metadata stays compatible", memoryLegacy, "", ""},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var archive bytes.Buffer
			writer := tar.NewWriter(&archive)
			manifest := []byte(`{"format":"full","format_version":1,"image":"alpine:old","box_options":{"env":[],"rootfs":{"Image":"alpine:old"}},"memory_checkpoint":` + tc.memory + `}`)
			if err := writer.WriteHeader(&tar.Header{Name: "manifest.json", Mode: 0600, Size: int64(len(manifest))}); err != nil {
				t.Fatal(err)
			}
			if _, err := writer.Write(manifest); err != nil {
				t.Fatal(err)
			}
			if err := writer.Close(); err != nil {
				t.Fatal(err)
			}
			path := filepath.Join(t.TempDir(), "source.boxlite")
			if err := os.WriteFile(path, archive.Bytes(), 0600); err != nil {
				t.Fatal(err)
			}
			size := int64(4096)
			source := &checkpoint.DownloadedArchive{Path: path, Artifact: checkpoint.Artifact{
				Reference:       checkpoint.Reference{Kind: checkpoint.KindFull},
				PinnedImage:     "alpine@sha256:" + strings.Repeat("a", 64),
				MemorySizeBytes: &size,
			}}
			adapted, err := (&Client{}).checkpointImportArchive(source, map[string]string{"BOXLITE_BOX_ID": "target"})
			if err != nil {
				t.Fatal(err)
			}
			file, err := os.Open(adapted)
			if err != nil {
				t.Fatal(err)
			}
			defer file.Close()
			reader := tar.NewReader(file)
			if header, err := reader.Next(); err != nil || header.Name != "manifest.json" {
				t.Fatalf("adapted manifest header: %#v %v", header, err)
			}
			var decoded struct {
				MemoryCheckpoint map[string]any `json:"memory_checkpoint"`
			}
			if err := json.NewDecoder(reader).Decode(&decoded); err != nil {
				t.Fatal(err)
			}
			model, modelPresent := decoded.MemoryCheckpoint["cpu_model"]
			fp, fpPresent := decoded.MemoryCheckpoint["cpu_fingerprint"]
			if tc.wantModel == "" {
				if modelPresent || fpPresent {
					t.Fatalf("legacy archive unexpectedly gained cpu fields: model=%v fp=%v", model, fp)
				}
				return
			}
			if !modelPresent || model != tc.wantModel {
				t.Fatalf("cpu_model = %v (present=%t), want %q", model, modelPresent, tc.wantModel)
			}
			if !fpPresent || fp != tc.wantFP {
				t.Fatalf("cpu_fingerprint = %v (present=%t), want %q", fp, fpPresent, tc.wantFP)
			}
		})
	}
}

func TestCheckpointImportArchiveValidatesMemoryMetadata(t *testing.T) {
	const (
		fullFormat = `,"format":"full","format_version":1`
		zeroMemory = fullFormat + `,"memory_checkpoint":{"memory_size_bytes":0,"state_size_bytes":256,"state_checksum":"sha256:state","memory_checksum":"sparse-sha256:memory"}`
		fullMemory = fullFormat + `,"memory_checkpoint":{"memory_size_bytes":4096,"state_size_bytes":256,"state_checksum":"sha256:state","memory_checksum":"sparse-sha256:memory"}`
		nullMemory = `,"memory_checkpoint": null`
		version8   = `,"version":8`
	)
	zero, full := int64(0), int64(4096)
	for _, tc := range []struct {
		name, fields, kind string
		size               *int64
		wantError          string
	}{
		{"legacy disk", "", "", nil, ""},
		{"explicit disk with null memory", nullMemory, checkpoint.KindDisk, nil, ""},
		{"disk with full format", `,"format":"full","format_version":1`, checkpoint.KindDisk, nil, `disk checkpoint manifest must not use format "full"`},
		{"disk with invalid format type", `,"format":123`, checkpoint.KindDisk, nil, "invalid checkpoint manifest format"},
		{"disk with invalid version", `,"version":"8"`, checkpoint.KindDisk, nil, "invalid checkpoint manifest version"},
		{"v8 without memory declared legacy disk", version8, "", nil, "disk checkpoint manifest must not use memory checkpoint archive version 8"},
		{"v8 without memory declared explicit disk", version8, checkpoint.KindDisk, nil, "disk checkpoint manifest must not use memory checkpoint archive version 8"},
		{"full with zero size", zeroMemory, checkpoint.KindFull, &zero, ""},
		{"full with positive size", fullMemory, checkpoint.KindFull, &full, ""},
		{"full missing format", `,"memory_checkpoint":{"memory_size_bytes":4096,"state_size_bytes":256,"state_checksum":"sha256:state","memory_checksum":"sparse-sha256:memory"}`, checkpoint.KindFull, &full, `full checkpoint manifest requires format "full"`},
		{"full with legacy v8", version8 + `,"memory_checkpoint":{"memory_size_bytes":4096,"state_size_bytes":256,"state_checksum":"sha256:state","memory_checksum":"sparse-sha256:memory"}`, checkpoint.KindFull, &full, `full checkpoint manifest requires format "full"`},
		{"full missing format_version", `,"format":"full","memory_checkpoint":{"memory_size_bytes":4096,"state_size_bytes":256,"state_checksum":"sha256:state","memory_checksum":"sparse-sha256:memory"}`, checkpoint.KindFull, &full, "full checkpoint manifest requires format_version >= 1"},
		{"full zero format_version", `,"format":"full","format_version":0,"memory_checkpoint":{"memory_size_bytes":4096,"state_size_bytes":256,"state_checksum":"sha256:state","memory_checksum":"sparse-sha256:memory"}`, checkpoint.KindFull, &full, "full checkpoint manifest requires format_version >= 1"},
		{"full invalid format_version", `,"format":"full","format_version":"1","memory_checkpoint":{"memory_size_bytes":4096,"state_size_bytes":256,"state_checksum":"sha256:state","memory_checksum":"sparse-sha256:memory"}`, checkpoint.KindFull, &full, "invalid checkpoint manifest format_version"},
		{"full missing state_size_bytes", fullFormat + `,"memory_checkpoint":{"memory_size_bytes":4096,"state_checksum":"sha256:state","memory_checksum":"sparse-sha256:memory"}`, checkpoint.KindFull, &full, "positive memory_checkpoint.state_size_bytes"},
		{"full zero state_size_bytes", fullFormat + `,"memory_checkpoint":{"memory_size_bytes":4096,"state_size_bytes":0,"state_checksum":"sha256:state","memory_checksum":"sparse-sha256:memory"}`, checkpoint.KindFull, &full, "positive memory_checkpoint.state_size_bytes"},
		{"full bad state_checksum prefix", fullFormat + `,"memory_checkpoint":{"memory_size_bytes":4096,"state_size_bytes":256,"state_checksum":"sparse-sha256:state","memory_checksum":"sparse-sha256:memory"}`, checkpoint.KindFull, &full, "state_checksum with sha256: prefix"},
		{"full empty state_checksum digest", fullFormat + `,"memory_checkpoint":{"memory_size_bytes":4096,"state_size_bytes":256,"state_checksum":"sha256:","memory_checksum":"sparse-sha256:memory"}`, checkpoint.KindFull, &full, "state_checksum with sha256: prefix"},
		{"full bad memory_checksum prefix", fullFormat + `,"memory_checkpoint":{"memory_size_bytes":4096,"state_size_bytes":256,"state_checksum":"sha256:state","memory_checksum":"sha256:memory"}`, checkpoint.KindFull, &full, "memory_checksum with sparse-sha256: prefix"},
		{"full empty memory_checksum digest", fullFormat + `,"memory_checkpoint":{"memory_size_bytes":4096,"state_size_bytes":256,"state_checksum":"sha256:state","memory_checksum":"sparse-sha256:"}`, checkpoint.KindFull, &full, "memory_checksum with sparse-sha256: prefix"},
		{"disk declared full", fullFormat, checkpoint.KindFull, &zero, "requires a nonnegative memory_checkpoint.memory_size_bytes"},
		{"null memory declared full", fullFormat + nullMemory, checkpoint.KindFull, &zero, "requires a nonnegative memory_checkpoint.memory_size_bytes"},
		{"full declared legacy disk", fullMemory, "", nil, `disk checkpoint manifest must not use format "full"`},
		{"full declared explicit disk", zeroMemory, checkpoint.KindDisk, nil, `disk checkpoint manifest must not use format "full"`},
		{"full with mismatched size", fullMemory, checkpoint.KindFull, &zero, "memory_size_bytes 4096 does not match artifact memorySizeBytes 0"},
		{"full with missing declared size", fullMemory, checkpoint.KindFull, nil, "artifact is missing memorySizeBytes"},
		{"full with negative manifest size", fullFormat + `,"memory_checkpoint":{"memory_size_bytes":-1,"state_size_bytes":256,"state_checksum":"sha256:state","memory_checksum":"sparse-sha256:memory"}`, checkpoint.KindFull, &zero, "requires a nonnegative memory_checkpoint.memory_size_bytes"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			manifest := `{"box_options":{"env":[]}` + tc.fields + `}`
			var archive bytes.Buffer
			writer := tar.NewWriter(&archive)
			if err := writer.WriteHeader(&tar.Header{Name: "manifest.json", Mode: 0600, Size: int64(len(manifest))}); err != nil {
				t.Fatal(err)
			}
			if _, err := io.WriteString(writer, manifest); err != nil {
				t.Fatal(err)
			}
			if err := writer.Close(); err != nil {
				t.Fatal(err)
			}
			dir := t.TempDir()
			path := filepath.Join(dir, "source.boxlite")
			if err := os.WriteFile(path, archive.Bytes(), 0600); err != nil {
				t.Fatal(err)
			}
			source := &checkpoint.DownloadedArchive{Path: path, Artifact: checkpoint.Artifact{
				Reference:       checkpoint.Reference{Kind: tc.kind},
				PinnedImage:     "alpine@sha256:" + strings.Repeat("a", 64),
				MemorySizeBytes: tc.size,
			}}
			output, err := (&Client{}).checkpointImportArchive(source, map[string]string{"BOXLITE_BOX_ID": "target"})
			if tc.wantError == "" {
				if err != nil || output == "" {
					t.Fatalf("valid archive rejected: %q %v", output, err)
				}
				return
			}
			if err == nil || !strings.Contains(err.Error(), tc.wantError) || output != "" {
				t.Errorf("want error containing %q and no output, got %q %v", tc.wantError, output, err)
			}
			files, err := filepath.Glob(filepath.Join(dir, "import-*.tar"))
			if err != nil || len(files) != 0 {
				t.Fatalf("unexpected temporary import files: %v %v", files, err)
			}
		})
	}
}

func TestCheckpointExportMemorySizeValidatesArchivePath(t *testing.T) {
	root := t.TempDir()
	destDir := filepath.Join(root, "stage")
	subDir := filepath.Join(destDir, "nested")
	if err := os.MkdirAll(subDir, 0700); err != nil {
		t.Fatal(err)
	}
	const manifest = `{"memory_checkpoint":{"memory_size_bytes":4096}}`
	var archive bytes.Buffer
	writer := tar.NewWriter(&archive)
	if err := writer.WriteHeader(&tar.Header{Name: "manifest.json", Mode: 0600, Size: int64(len(manifest))}); err != nil {
		t.Fatal(err)
	}
	if _, err := io.WriteString(writer, manifest); err != nil {
		t.Fatal(err)
	}
	if err := writer.Close(); err != nil {
		t.Fatal(err)
	}
	valid := filepath.Join(destDir, "archive.boxlite")
	outside := filepath.Join(root, "outside.boxlite")
	nested := filepath.Join(subDir, "archive.boxlite")
	for _, path := range []string{valid, outside, nested} {
		if err := os.WriteFile(path, archive.Bytes(), 0600); err != nil {
			t.Fatal(err)
		}
	}
	link := filepath.Join(destDir, "link.boxlite")
	if err := os.Symlink(outside, link); err != nil {
		t.Fatal(err)
	}
	if size, err := readExportedCheckpointMemorySizeBytes(destDir, valid); err != nil || size == nil || *size != 4096 {
		t.Fatalf("valid archive memory size: %v, %v", size, err)
	}
	for _, tc := range []struct{ name, path, wantError string }{
		{"outside", outside, "outside its private directory"},
		{"parent traversal", destDir + "/../outside.boxlite", "outside its private directory"},
		{"nested", nested, "outside its private directory"},
		{"traversal back inside", subDir + "/../archive.boxlite", "outside its private directory"},
		{"directory", subDir, "must be a regular file"},
		{"destination itself", destDir, "outside its private directory"},
		{"mixed path types", "relative.boxlite", "outside its private directory"},
		{"missing", filepath.Join(destDir, "missing.boxlite"), "checkpoint archive"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			if size, err := readExportedCheckpointMemorySizeBytes(destDir, tc.path); err == nil || !strings.Contains(err.Error(), tc.wantError) || size != nil {
				t.Fatalf("want path rejection %q before reading memory size, got %v, %v", tc.wantError, size, err)
			}
		})
	}
	if size, err := readExportedCheckpointMemorySizeBytes(destDir, link); !errors.Is(err, unix.ELOOP) || size != nil {
		t.Errorf("expected no-follow open to reject a symlink, got %v, %v", size, err)
	}
	if retained, err := os.ReadFile(outside); err != nil || !bytes.Equal(retained, archive.Bytes()) {
		t.Fatalf("outside archive removed or changed: %v", err)
	}
}

func TestCheckpointExportMemorySizeRejectsFIFOWithoutWriter(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "export.boxlite")
	if err := unix.Mkfifo(path, 0600); err != nil {
		t.Fatal(err)
	}
	type result struct {
		size *int64
		err  error
	}
	done := make(chan result, 1)
	go func() {
		size, err := readExportedCheckpointMemorySizeBytes(dir, path)
		done <- result{size, err}
	}()
	select {
	case got := <-done:
		if got.err == nil || !strings.Contains(got.err.Error(), "must be a regular file") || got.size != nil {
			t.Fatalf("expected FIFO rejection, got %v, %v", got.size, got.err)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("reading exported checkpoint blocked on a FIFO with no writer")
	}
}

func TestReadCheckpointMemorySizeBytesRejectsInvalidMetadata(t *testing.T) {
	for _, tc := range []struct{ name, data, wantError string }{
		{"invalid JSON", `{`, "unexpected end of JSON input"},
		{"missing metadata", `{}`, "requires a nonnegative memory_checkpoint.memory_size_bytes"},
		{"invalid metadata", `{"memory_checkpoint":false}`, "invalid checkpoint manifest memory_checkpoint:"},
		{"missing size", `{"memory_checkpoint":{}}`, "requires a nonnegative memory_checkpoint.memory_size_bytes"},
		{"null size", `{"memory_checkpoint":{"memory_size_bytes":null}}`, "requires a nonnegative memory_checkpoint.memory_size_bytes"},
		{"negative size", `{"memory_checkpoint":{"memory_size_bytes":-1}}`, "requires a nonnegative memory_checkpoint.memory_size_bytes"},
		{"string size", `{"memory_checkpoint":{"memory_size_bytes":"1"}}`, "invalid checkpoint manifest memory_checkpoint.memory_size_bytes:"},
		{"fractional size", `{"memory_checkpoint":{"memory_size_bytes":1.5}}`, "invalid checkpoint manifest memory_checkpoint.memory_size_bytes:"},
		{"size overflow", `{"memory_checkpoint":{"memory_size_bytes":9223372036854775808}}`, "invalid checkpoint manifest memory_checkpoint.memory_size_bytes:"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var archive bytes.Buffer
			writer := tar.NewWriter(&archive)
			if err := writer.WriteHeader(&tar.Header{Name: "manifest.json", Mode: 0600, Size: int64(len(tc.data))}); err != nil {
				t.Fatal(err)
			}
			if _, err := io.WriteString(writer, tc.data); err != nil {
				t.Fatal(err)
			}
			if err := writer.Close(); err != nil {
				t.Fatal(err)
			}
			path := filepath.Join(t.TempDir(), "source.boxlite")
			if err := os.WriteFile(path, archive.Bytes(), 0600); err != nil {
				t.Fatal(err)
			}
			if size, err := readExportedCheckpointMemorySizeBytes(filepath.Dir(path), path); err == nil || !strings.Contains(err.Error(), tc.wantError) || size != nil {
				t.Fatalf("want error containing %q, got %v, %v", tc.wantError, size, err)
			}
		})
	}
}

func TestCheckpointImportArchiveRejectsDamagedPrefixAndCleansPartialOutput(t *testing.T) {
	manifest := []byte(`{"box_options":{"env":[]}}`)
	prefix := func(name string, size int64, data []byte) []byte {
		var buffer bytes.Buffer
		writer := tar.NewWriter(&buffer)
		if err := writer.WriteHeader(&tar.Header{Name: name, Mode: 0600, Size: size}); err != nil {
			t.Fatal(err)
		}
		if _, err := writer.Write(data); err != nil {
			t.Fatal(err)
		}
		if int64(len(data)) == size {
			if err := writer.Close(); err != nil {
				t.Fatal(err)
			}
		}
		return buffer.Bytes()
	}
	valid := prefix("manifest.json", int64(len(manifest)), manifest)
	encoder, err := zstd.NewWriter(nil)
	if err != nil {
		t.Fatal(err)
	}
	defer encoder.Close()
	// The first frame yields a complete manifest; the next frame fails only
	// after the adapter has created its output and starts copying the disk tail.
	damagedTail := append(encoder.EncodeAll(valid[:1024], nil), []byte("broken-zstd-frame")...)
	cases := map[string][]byte{
		"short magic":             {1, 2, 3},
		"short header":            []byte("incomplete tar"),
		"invalid header":          bytes.Repeat([]byte{1}, 512),
		"wrong first member":      prefix("disk.qcow2", 0, nil),
		"oversized manifest":      prefix("manifest.json", (1<<20)+1, nil),
		"truncated manifest":      prefix("manifest.json", 20, []byte("{}")),
		"truncated padding":       valid[:512+len(manifest)],
		"invalid manifest":        prefix("manifest.json", 1, []byte("{")),
		"damaged compressed tail": damagedTail,
	}
	for name, data := range cases {
		t.Run(name, func(t *testing.T) {
			dir := t.TempDir()
			path := filepath.Join(dir, "source.boxlite")
			if err := os.WriteFile(path, data, 0600); err != nil {
				t.Fatal(err)
			}
			if name == "short magic" || name == "short header" {
				if size, err := readExportedCheckpointMemorySizeBytes(dir, path); size != nil || !errors.Is(err, io.ErrUnexpectedEOF) && !errors.Is(err, io.EOF) {
					t.Fatalf("expected truncated export error, got %v, %v", size, err)
				}
			}
			source := &checkpoint.DownloadedArchive{Path: path, Artifact: checkpoint.Artifact{PinnedImage: "alpine@sha256:" + strings.Repeat("a", 64)}}
			if output, err := (&Client{}).checkpointImportArchive(source, map[string]string{"BOXLITE_BOX_ID": "target"}); err == nil || output != "" {
				t.Fatalf("damaged archive accepted: %q %v", output, err)
			}
			files, err := filepath.Glob(filepath.Join(dir, "import-*.tar"))
			if err != nil || len(files) != 0 {
				t.Fatalf("partial output retained: %v %v", files, err)
			}
			retained, err := os.ReadFile(path)
			if err != nil || !bytes.Equal(retained, data) {
				t.Fatal("failed adaptation modified the source")
			}
		})
	}
	source := &checkpoint.DownloadedArchive{Path: filepath.Join(t.TempDir(), "missing.boxlite")}
	if _, err := (&Client{}).checkpointImportArchive(source, nil); !os.IsNotExist(err) {
		t.Fatalf("missing source: %v", err)
	}
}
