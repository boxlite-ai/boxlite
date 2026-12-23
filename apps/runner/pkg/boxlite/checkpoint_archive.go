// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"archive/tar"
	"bufio"
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"slices"
	"sort"
	"strings"

	"github.com/boxlite-ai/runner/pkg/checkpoint"
	"github.com/klauspost/compress/zstd"
	"golang.org/x/sys/unix"
)

var checkpointPlatformEnvKeys = []string{
	"BOXLITE_BOX_ID", "BOXLITE_OTEL_ENDPOINT", "BOXLITE_ORGANIZATION_ID",
	"BOXLITE_REGION_ID", "BOXLITE_TRACEPARENT", "BOXLITE_TRACESTATE",
}

// checkpointArchiveReader decodes the archive without taking ownership of file.
func checkpointArchiveReader(file *os.File) (io.Reader, func(), error) {
	reader := bufio.NewReader(file)
	magic, err := reader.Peek(4)
	if err != nil {
		return nil, nil, err
	}
	if bytes.Equal(magic, []byte{0x28, 0xb5, 0x2f, 0xfd}) {
		decoder, err := zstd.NewReader(reader, zstd.WithDecoderConcurrency(1))
		if err != nil {
			return nil, nil, err
		}
		return decoder, decoder.Close, nil
	}
	return reader, func() {}, nil
}

// Read exactly the manifest member, leaving input positioned at the raw tar tail.
func readCheckpointManifest(input io.Reader) (*tar.Header, []byte, error) {
	headerBytes := make([]byte, 512)
	if _, err := io.ReadFull(input, headerBytes); err != nil {
		return nil, nil, err
	}
	header, err := tar.NewReader(bytes.NewReader(headerBytes)).Next()
	if err != nil {
		return nil, nil, err
	}
	if header.Name != "manifest.json" || header.Typeflag != tar.TypeReg || header.Size < 0 || header.Size > 1<<20 {
		return nil, nil, fmt.Errorf("native checkpoint must begin with a manifest of at most 1 MiB")
	}
	manifest := make([]byte, header.Size)
	if _, err := io.ReadFull(input, manifest); err != nil {
		return nil, nil, err
	}
	if _, err := io.CopyN(io.Discard, input, (512-header.Size%512)%512); err != nil {
		return nil, nil, err
	}
	return header, manifest, nil
}

func readExportedCheckpointMemorySizeBytes(destDir, archive string) (*int64, error) {
	// Rel cleans its inputs; reject traversal in the original archive path too.
	relative, err := filepath.Rel(destDir, archive)
	if err != nil || relative == "." || relative == ".." || filepath.Dir(relative) != "." || archive != filepath.Clean(archive) {
		return nil, fmt.Errorf("checkpoint exporter returned an archive outside its private directory")
	}
	// Validate the opened file itself; opening a FIFO must not wait for a writer.
	file, err := os.OpenFile(archive, os.O_RDONLY|unix.O_NOFOLLOW|unix.O_NONBLOCK, 0)
	if err != nil {
		return nil, fmt.Errorf("open full checkpoint archive: %w", err)
	}
	defer file.Close()
	info, err := file.Stat()
	if err != nil {
		return nil, fmt.Errorf("stat full checkpoint archive: %w", err)
	}
	if !info.Mode().IsRegular() {
		return nil, fmt.Errorf("full checkpoint archive must be a regular file")
	}
	size, err := readCheckpointMemorySizeBytes(file)
	if err != nil {
		return nil, fmt.Errorf("read full checkpoint memory size: %w", err)
	}
	return size, nil
}

func readCheckpointMemorySizeBytes(file *os.File) (*int64, error) {
	input, closeArchive, err := checkpointArchiveReader(file)
	if err != nil {
		return nil, err
	}
	defer closeArchive()
	_, data, err := readCheckpointManifest(input)
	if err != nil {
		return nil, err
	}
	var manifest map[string]json.RawMessage
	if err := json.Unmarshal(data, &manifest); err != nil {
		return nil, err
	}
	return checkpointMemorySizeBytes(manifest["memory_checkpoint"])
}

func checkpointMemorySizeBytes(memory json.RawMessage) (*int64, error) {
	var metadata map[string]json.RawMessage
	if len(memory) != 0 {
		if err := json.Unmarshal(memory, &metadata); err != nil {
			return nil, fmt.Errorf("invalid checkpoint manifest memory_checkpoint: %w", err)
		}
	}
	var size *int64
	if data := metadata["memory_size_bytes"]; len(data) != 0 {
		if err := json.Unmarshal(data, &size); err != nil {
			return nil, fmt.Errorf("invalid checkpoint manifest memory_checkpoint.memory_size_bytes: %w", err)
		}
	}
	if size == nil || *size < 0 {
		return nil, fmt.Errorf("checkpoint manifest requires a nonnegative memory_checkpoint.memory_size_bytes")
	}
	return size, nil
}

func validateFullCheckpointDualFiles(memory json.RawMessage) error {
	var metadata map[string]json.RawMessage
	if err := json.Unmarshal(memory, &metadata); err != nil {
		return fmt.Errorf("invalid checkpoint manifest memory_checkpoint: %w", err)
	}
	var stateSize *int64
	if raw := metadata["state_size_bytes"]; len(raw) != 0 {
		if err := json.Unmarshal(raw, &stateSize); err != nil {
			return fmt.Errorf("invalid checkpoint manifest memory_checkpoint.state_size_bytes: %w", err)
		}
	}
	if stateSize == nil || *stateSize <= 0 {
		return fmt.Errorf("checkpoint manifest requires a positive memory_checkpoint.state_size_bytes")
	}
	var stateChecksum string
	if raw := metadata["state_checksum"]; len(raw) != 0 {
		if err := json.Unmarshal(raw, &stateChecksum); err != nil {
			return fmt.Errorf("invalid checkpoint manifest memory_checkpoint.state_checksum: %w", err)
		}
	}
	if !strings.HasPrefix(stateChecksum, "sha256:") || len(stateChecksum) == len("sha256:") {
		return fmt.Errorf("checkpoint manifest requires memory_checkpoint.state_checksum with sha256: prefix")
	}
	var memoryChecksum string
	if raw := metadata["memory_checksum"]; len(raw) != 0 {
		if err := json.Unmarshal(raw, &memoryChecksum); err != nil {
			return fmt.Errorf("invalid checkpoint manifest memory_checkpoint.memory_checksum: %w", err)
		}
	}
	if !strings.HasPrefix(memoryChecksum, "sparse-sha256:") || len(memoryChecksum) == len("sparse-sha256:") {
		return fmt.Errorf("checkpoint manifest requires memory_checkpoint.memory_checksum with sparse-sha256: prefix")
	}
	return nil
}

func validateCheckpointImportMemory(data []byte, artifact checkpoint.Artifact) error {
	var manifest map[string]json.RawMessage
	if err := json.Unmarshal(data, &manifest); err != nil {
		return err
	}
	var format string
	if raw, ok := manifest["format"]; ok {
		if err := json.Unmarshal(raw, &format); err != nil {
			return fmt.Errorf("invalid checkpoint manifest format: %w", err)
		}
	}
	memory := manifest["memory_checkpoint"]
	switch artifact.NormalizedKind() {
	case checkpoint.KindDisk:
		if format == "full" {
			return fmt.Errorf("disk checkpoint manifest must not use format %q", format)
		}
		if len(memory) != 0 && !bytes.Equal(memory, []byte("null")) {
			return fmt.Errorf("disk checkpoint manifest must not contain a non-null memory_checkpoint")
		}
		var version uint32
		if raw, ok := manifest["version"]; ok {
			if err := json.Unmarshal(raw, &version); err != nil {
				return fmt.Errorf("invalid checkpoint manifest version: %w", err)
			}
		}
		// Reject legacy version-8 draft manifests as disk checkpoints.
		if version == 8 {
			return fmt.Errorf("disk checkpoint manifest must not use memory checkpoint archive version %d", version)
		}
	case checkpoint.KindFull:
		if format != "full" {
			return fmt.Errorf("full checkpoint manifest requires format \"full\"")
		}
		var formatVersion uint32
		if raw, ok := manifest["format_version"]; ok {
			if err := json.Unmarshal(raw, &formatVersion); err != nil {
				return fmt.Errorf("invalid checkpoint manifest format_version: %w", err)
			}
		}
		if formatVersion < 1 {
			return fmt.Errorf("full checkpoint manifest requires format_version >= 1")
		}
		size, err := checkpointMemorySizeBytes(memory)
		if err != nil {
			return err
		}
		if err := validateFullCheckpointDualFiles(memory); err != nil {
			return err
		}
		if artifact.MemorySizeBytes == nil {
			return fmt.Errorf("full checkpoint artifact is missing memorySizeBytes")
		}
		if *size != *artifact.MemorySizeBytes {
			return fmt.Errorf("checkpoint manifest memory_size_bytes %d does not match artifact memorySizeBytes %d", *size, *artifact.MemorySizeBytes)
		}
	}
	return nil
}

func (c *Client) checkpointImportArchive(source *checkpoint.DownloadedArchive, env map[string]string) (string, error) {
	return prepareImportArchive(source.Path, func(data []byte) ([]byte, error) {
		if err := validateCheckpointImportMemory(data, source.Artifact); err != nil {
			return nil, err
		}
		return c.checkpointImportManifest(data, source.Artifact, env)
	})
}

// Local binds must exist at boot, even for writable mounts, in both the
// legacy volumes and the typed mounts a native archive carries since version
// 7. Cloud and managed storage have their own resolution rules. Report only
// the guest path.
func validateImportMounts(options map[string]json.RawMessage) error {
	var volumes []struct {
		Host    string  `json:"host_path"`
		Guest   string  `json:"guest_path"`
		Cloud   bool    `json:"cloud_volume"`
		Managed *string `json:"managed_volume"`
	}
	if raw := options["volumes"]; len(raw) > 0 {
		if err := json.Unmarshal(raw, &volumes); err != nil {
			return err
		}
	}
	for _, volume := range volumes {
		if volume.Cloud || volume.Managed != nil || volume.Host == "" {
			continue
		}
		if err := localImportBind(volume.Host, volume.Guest); err != nil {
			return err
		}
	}
	var mounts []struct {
		Type   string `json:"type"`
		Source string `json:"source"`
		Target string `json:"target"`
	}
	if raw := options["mounts"]; len(raw) > 0 {
		if err := json.Unmarshal(raw, &mounts); err != nil {
			return err
		}
	}
	for _, mount := range mounts {
		if mount.Type != "bind" {
			continue
		}
		if err := localImportBind(mount.Source, mount.Target); err != nil {
			return err
		}
	}
	return nil
}

func localImportBind(host, guest string) error {
	if host != "" {
		if _, err := os.Stat(host); err == nil {
			return nil
		}
	}
	return fmt.Errorf("checkpoint mount %s is unavailable on this Runner", guest)
}

// Native export writes manifest.json first. Replace only that member, then copy
// the raw tar tail unchanged: decoding/re-encoding disk members with Go's tar
// writer would lose GNU sparse metadata. Native import owns all disk validation.
// Return the original path when a migration needs no manifest change.
func prepareImportArchive(path string, rewrite func([]byte) ([]byte, error)) (_ string, err error) {
	file, err := os.Open(path)
	if err != nil {
		return "", err
	}
	defer file.Close()
	input, closeArchive, err := checkpointArchiveReader(file)
	if err != nil {
		return "", err
	}
	defer closeArchive()
	header, manifest, err := readCheckpointManifest(input)
	if err != nil {
		return "", err
	}
	updated, err := rewrite(manifest)
	if err != nil {
		return "", err
	}
	if bytes.Equal(updated, manifest) {
		return path, nil
	}
	manifest = updated
	var prefix bytes.Buffer
	writer := tar.NewWriter(&prefix)
	header.Size = int64(len(manifest))
	if err := writer.WriteHeader(header); err != nil {
		return "", err
	}
	if _, err := writer.Write(manifest); err != nil {
		return "", err
	}
	if err := writer.Close(); err != nil {
		return "", err
	}
	output, err := os.CreateTemp(filepath.Dir(path), "import-*.tar")
	if err != nil {
		return "", err
	}
	defer func() {
		err = errors.Join(err, output.Close())
		if err != nil {
			_ = os.Remove(output.Name())
		}
	}()
	// Close appends two zero blocks; the original tail already contains them.
	if _, err := output.Write(prefix.Bytes()[:prefix.Len()-1024]); err != nil {
		return "", err
	}
	if _, err := io.Copy(output, input); err != nil {
		return "", err
	}
	return output.Name(), nil
}

func (c *Client) checkpointImportManifest(data []byte, artifact checkpoint.Artifact, env map[string]string) ([]byte, error) {
	pinned, err := checkpoint.PinImage(artifact.PinnedImage, "")
	if err != nil {
		return nil, err
	}
	if env["BOXLITE_BOX_ID"] == "" {
		return nil, fmt.Errorf("checkpoint requires a target box ID")
	}
	for key, value := range env {
		if !slices.Contains(checkpointPlatformEnvKeys, key) || strings.ContainsRune(value, 0) {
			return nil, fmt.Errorf("checkpoint platform environment accepts only reserved identity keys")
		}
	}
	var manifest map[string]json.RawMessage
	if err := json.Unmarshal(data, &manifest); err != nil {
		return nil, err
	}
	var options map[string]json.RawMessage
	if err := json.Unmarshal(manifest["box_options"], &options); err != nil || options == nil {
		return nil, fmt.Errorf("checkpoint manifest has no editable box_options")
	}
	full := artifact.NormalizedKind() == checkpoint.KindFull
	// Only migration exports retain the captured native ID.
	if artifact.SourceNativeID != "" {
		if raw, ok := options["secrets"]; ok {
			var secrets []json.RawMessage
			if json.Unmarshal(raw, &secrets) != nil || len(secrets) != 0 {
				return nil, fmt.Errorf("migration archive contains secret bindings")
			}
		}
		if err := c.rebindMigrationAgents(options, artifact.RequiresAgents, full); err != nil {
			return nil, err
		}
	} else if _, err := c.rebindCheckpointVolumes(options, full); err != nil {
		return nil, err
	}
	if err := validateImportMounts(options); err != nil {
		return nil, err
	}
	var variables [][2]string
	if err := json.Unmarshal(options["env"], &variables); err != nil && len(options["env"]) != 0 {
		return nil, err
	}
	variables = slices.DeleteFunc(variables, func(pair [2]string) bool {
		return slices.Contains(checkpointPlatformEnvKeys, pair[0])
	})
	keys := make([]string, 0, len(env))
	for key := range env {
		keys = append(keys, key)
	}
	sort.Strings(keys)
	for _, key := range keys {
		variables = append(variables, [2]string{key, env[key]})
	}
	options["env"], _ = json.Marshal(variables)
	options["rootfs"], _ = json.Marshal(map[string]string{"Image": pinned})
	manifest["image"], _ = json.Marshal(pinned)
	manifest["box_options"], err = json.Marshal(options)
	if err != nil {
		return nil, err
	}
	return json.Marshal(manifest)
}

type migrationBind struct {
	Host     string  `json:"host_path"`
	Guest    string  `json:"guest_path"`
	ReadOnly bool    `json:"read_only"`
	Cloud    *bool   `json:"cloud_volume"`
	Managed  *string `json:"managed_volume,omitempty"`
	SubPath  *string `json:"sub_path,omitempty"`
}

// Compare archive paths literally. Never resolve them on the destination.
func migrationAgentBinds(root string, binds []migrationBind) bool {
	for _, v := range binds {
		if !v.ReadOnly || (v.Cloud != nil && *v.Cloud) || v.Managed != nil || v.SubPath != nil {
			return false
		}
	}
	switch len(binds) {
	case 1:
		prefix := filepath.Join(root, agentTarget, ".bundles") + "/"
		return binds[0].Guest == agentTarget && (binds[0].Host == filepath.Join(root, agentTarget) || hasMountDigest(binds[0].Host, prefix))
	case 2:
		// These versions identify the split layout in existing archives,
		// independently of the releases installed on this Runner.
		codex, openCode := binds[0], binds[1]
		if codex.Guest == openCodeTarget {
			codex, openCode = openCode, codex
		}
		return codex.Cloud != nil && openCode.Cloud != nil &&
			codex.Guest == codexTarget && openCode.Guest == openCodeTarget &&
			openCode.Host == filepath.Join(root, openCodeTarget, "2.2.2/linux-amd64") &&
			hasMountDigest(codex.Host, filepath.Join(root, codexTarget, "0.177.4/linux-amd64-"))
	default:
		return false
	}
}

func hasMountDigest(path, prefix string) bool {
	hash, ok := strings.CutPrefix(path, prefix)
	return ok && len(hash) == 64 && strings.Trim(hash, "0123456789abcdef") == ""
}

func decodeMigrationBinds(options map[string]json.RawMessage) ([]migrationBind, error) {
	if raw, ok := options["mounts"]; ok {
		var mounts []json.RawMessage
		if err := json.Unmarshal(raw, &mounts); err != nil || mounts == nil || len(mounts) != 0 {
			return nil, checkpoint.ErrMigrationMounts
		}
	}
	raw, ok := options["volumes"]
	if !ok {
		return nil, nil
	}
	var volumes []migrationBind
	decoder := json.NewDecoder(bytes.NewReader(raw))
	decoder.DisallowUnknownFields()
	if err := decoder.Decode(&volumes); err != nil || volumes == nil {
		return nil, checkpoint.ErrMigrationMounts
	}
	return volumes, nil
}

func (c *Client) agentBinds(volumes []migrationBind) ([]migrationBind, error) {
	if len(volumes) == 0 {
		return nil, nil
	}
	root, _ := c.agentRoot()
	if !migrationAgentBinds(root, volumes) {
		return nil, checkpoint.ErrMigrationMounts
	}
	return volumes, nil
}

func (c *Client) CheckMigrationAgents() error {
	_, err := c.prepareMigrationAgents()
	return err
}

func (c *Client) prepareMigrationAgents() (agentMounts, error) {
	plan, err := c.planAgentMounts(nil)
	if err != nil {
		return agentMounts{}, fmt.Errorf("check migration Agent directory: %w", err)
	}
	// A source snapshot cannot tell us which tools the Box used.
	if !plan.openCode {
		return agentMounts{}, fmt.Errorf("migration requires OpenCode on the destination")
	}
	root, owner := c.agentRoot()
	if err := checkAgentDirectory(filepath.Join(root, codexTarget), owner); err != nil {
		return agentMounts{}, fmt.Errorf("migration requires Codex on the destination: %w", err)
	}
	return plan, nil
}

func (c *Client) rebindMigrationAgents(options map[string]json.RawMessage, required, full bool) error {
	binds, err := decodeMigrationBinds(options)
	if err != nil {
		return err
	}
	binds, err = c.agentBinds(binds)
	if err != nil || (len(binds) == 0 && !required) {
		return err
	}
	plan, err := c.prepareMigrationAgents()
	if err != nil {
		return err
	}
	if full && len(binds) == 2 {
		root, _ := c.agentRoot()
		for i := range binds {
			binds[i].Host = filepath.Join(root, binds[i].Guest)
		}
		options["volumes"], err = json.Marshal(binds)
		return err
	}
	options["volumes"], err = json.Marshal([]migrationBind{{
		Host: plan.source, Guest: agentTarget, ReadOnly: true, Cloud: new(bool),
	}})
	return err
}
