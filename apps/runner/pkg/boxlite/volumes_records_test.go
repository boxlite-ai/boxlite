// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"context"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"time"
)

func volumeTestDir(t *testing.T, path string) string {
	t.Helper()
	if err := os.MkdirAll(path, 0755); err != nil {
		t.Fatal(err)
	}
	return path
}

func volumeTestFile(t *testing.T, path, contents string) {
	t.Helper()
	if err := os.WriteFile(path, []byte(contents), 0600); err != nil {
		t.Fatal(err)
	}
}

func TestVolumeRecordMergePreservesLegacyReferences(t *testing.T) {
	base := t.TempDir()
	useVolumeMountBasePath(t, base)
	c := testClient(t)
	dir := volumeTestDir(t, getVolumeMountRecordDir())
	legacy := filepath.Join(base, volumeMountPrefix+"old")
	volumeTestFile(t, filepath.Join(dir, "box.json"), fmt.Sprintf(`{"paths":[%q]}`, legacy))
	root := filepath.Join(base, filestoreMountPrefix+"shared")
	mounts := []volumeMount{
		{backend: volumeBackendFilestore, rootPath: root, filestoreInstance: "shared", dataDir: root + "/a"},
		{backend: volumeBackendFilestore, rootPath: root, filestoreInstance: "shared", dataDir: root + "/b"},
		{backend: volumeBackendFilestore, rootPath: root + "-2", filestoreInstance: "shared-2"},
	}
	for range 2 {
		if err := c.mergeBoxVolumeMountRecord(t.Context(), "box", mounts); err != nil {
			t.Fatal(err)
		}
	}
	record, err := c.readBoxVolumeMountRecord("box")
	if err != nil {
		t.Fatal(err)
	}
	want := boxVolumeMountEntry{Backend: volumeBackendS3, RootPath: legacy}
	if record.BoxID != "box" || len(record.Entries) != 4 || record.Entries[0] != want {
		t.Fatalf("unexpected record after repeated merge: %+v", record)
	}
	instances, err := c.readFilestoreInstancesFromRecord("box")
	if err != nil || !slices.Equal(instances, []string{"shared", "shared-2"}) {
		t.Fatalf("distinct instances = %q, err = %v", instances, err)
	}
}

func TestVolumeRecordEmptyInputsDoNotTouchDisk(t *testing.T) {
	useVolumeMountBasePath(t, t.TempDir())
	c := testClient(t)
	ctx := t.Context()
	for _, err := range []error{
		c.mergeBoxVolumeMountRecord(ctx, "box", nil),
		c.recordBoxVolumeMounts(ctx, "box", nil),
		c.removeBoxVolumeMountRecord(ctx, ""),
		c.ensureVolumeMountsFromMetadata(ctx, "box", map[string]string{}),
		c.ensureVolumeMountsFromMetadata(ctx, "box", map[string]string{"volumes": "not json"}),
	} {
		if err != nil {
			t.Fatal(err)
		}
	}
	if _, err := os.Stat(getVolumeMountRecordDir()); !os.IsNotExist(err) {
		t.Fatalf("unexpected record directory: %v", err)
	}
}

func TestVolumeRecordReplayClassifiesWriteFailures(t *testing.T) {
	for _, failAt := range []int{1, 2} {
		t.Run([]string{"", "merge", "final"}[failAt], func(t *testing.T) {
			useVolumeMountBasePath(t, t.TempDir())
			t.Setenv("PATH", t.TempDir())
			c := testClient(t)
			installFakeFilestoreMounts(t, c)
			failure := errors.New("record write failed")
			writes := 0
			c.writeRecordSeam = func(context.Context, string, boxVolumeMountRecord) error {
				writes++
				if writes == failAt {
					return failure
				}
				return nil
			}
			err := c.ensureVolumeMountsFromMetadata(t.Context(), "box", map[string]string{
				"volumes": `[{"volumeId":"data","filestore":{"instance":"store","server":"10.0.0.7","export":"/vol1"}}]`,
			})
			if writes != failAt || !isFilestoreVolumePreparationError(err) || !errors.Is(err, failure) {
				t.Fatalf("writes = %d, expected classified write failure, got %v", writes, err)
			}
		})
	}
}

func TestVolumeRecordPersistenceFailures(t *testing.T) {
	useVolumeMountBasePath(t, t.TempDir())
	c := testClient(t)
	ctx := t.Context()
	dir := getVolumeMountRecordDir()
	volumeTestFile(t, dir, "not a directory")
	mounts := []volumeMount{{backend: volumeBackendS3, rootPath: "bucket"}}
	if err := c.recordBoxVolumeMounts(ctx, "box", mounts); err == nil || !strings.Contains(err.Error(), "create volume mount record directory") {
		t.Fatalf("expected record directory failure, got %v", err)
	}
	if _, err := c.getRecordedVolumeMounts(); err == nil {
		t.Fatal("accepted a file as the record directory")
	}
	if err := os.Remove(dir); err != nil {
		t.Fatal(err)
	}
	blocked := volumeTestDir(t, filepath.Join(dir, "box.json"))
	volumeTestFile(t, filepath.Join(blocked, "keep"), "local data")
	if err := c.recordBoxVolumeMounts(ctx, "nested/id", mounts); err == nil || !strings.Contains(err.Error(), "create temp") {
		t.Fatalf("expected invalid temporary filename, got %v", err)
	}
	if err := c.recordBoxVolumeMounts(ctx, "box", mounts); err == nil || !strings.Contains(err.Error(), "replace volume mount record") {
		t.Fatalf("expected replacement failure, got %v", err)
	}
	if err := c.mergeBoxVolumeMountRecord(ctx, "box", mounts); err == nil {
		t.Fatal("merged into unreadable record")
	}
	if _, err := c.readFilestoreInstancesFromRecord("box"); err == nil {
		t.Fatal("treated unreadable record as absent")
	}
	if err := c.removeBoxVolumeMountRecord(ctx, "box"); err == nil {
		t.Fatal("ignored record removal failure")
	}
	if entries, err := os.ReadDir(dir); err != nil || len(entries) != 1 || entries[0].Name() != "box.json" {
		t.Fatalf("failed replacement leaked a temporary file: %v, %v", entries, err)
	}
}

func TestVolumeCleanupRequiresReadableRecords(t *testing.T) {
	base := t.TempDir()
	useVolumeMountBasePath(t, base)
	c := testClient(t)
	root := volumeTestDir(t, filepath.Join(base, volumeMountPrefix+"data"))
	c.testProbeRunner = func(_ context.Context, path string) (bool, error) {
		t.Errorf("cleanup probed %s despite unreadable ownership", path)
		return false, nil
	}
	dir := volumeTestDir(t, getVolumeMountRecordDir())
	path := filepath.Join(dir, "box.json")
	volumeTestFile(t, path, `{"entries":"invalid"}`)
	if _, err := c.readFilestoreInstancesFromRecord("box"); err == nil {
		t.Fatal("accepted malformed entries")
	}
	c.CleanupOrphanedVolumeMounts(t.Context())
	if err := os.Remove(path); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(path, path); err != nil {
		t.Fatal(err)
	}
	c.CleanupOrphanedVolumeMounts(t.Context())
	if _, err := os.Stat(root); err != nil {
		t.Fatalf("cleanup removed candidate: %v", err)
	}
}

func TestVolumeCleanupHonorsDryRunIntervalAndRecency(t *testing.T) {
	base := t.TempDir()
	useVolumeMountBasePath(t, base)
	c := testClient(t)
	dir := volumeTestDir(t, getVolumeMountRecordDir())
	volumeTestFile(t, filepath.Join(dir, "partial.tmp"), "incomplete")
	volumeTestDir(t, filepath.Join(dir, "ignored.json"))
	bucket := volumeTestDir(t, filepath.Join(base, volumeMountPrefix+"recent"))
	store := volumeTestDir(t, filepath.Join(base, filestoreMountPrefix+"recent"))
	var probes []string
	c.testProbeRunner = func(_ context.Context, path string) (bool, error) {
		probes = append(probes, path)
		return false, nil
	}
	c.volumeCleanup = volumeCleanupConfig{dryRun: true, interval: time.Hour}
	c.CleanupOrphanedVolumeMounts(t.Context())
	c.volumeCleanup.dryRun = false
	c.CleanupOrphanedVolumeMounts(t.Context())
	if len(probes) != 0 {
		t.Fatalf("dry run or throttled pass probed %q", probes)
	}
	c.volumeCleanup = volumeCleanupConfig{exclusionPeriod: time.Hour}
	c.CleanupOrphanedVolumeMounts(t.Context())
	if !slices.Equal(probes, []string{store}) {
		t.Fatalf("expected only Filestore reclaim, got %q", probes)
	}
	old := time.Unix(1000000000, 0)
	if err := os.Chtimes(bucket, old, old); err != nil {
		t.Fatal(err)
	}
	c.CleanupOrphanedVolumeMounts(t.Context())
	if !slices.Equal(probes, []string{store, bucket}) || c.isRecentlyCreated(bucket, time.Hour) {
		t.Fatalf("expected old bucket reclaimed, probes = %q", probes)
	}
}

func TestVolumeCleanupPreservesLocalData(t *testing.T) {
	base := t.TempDir()
	useVolumeMountBasePath(t, base)
	c := testClient(t)
	root := volumeTestDir(t, filepath.Join(base, volumeMountPrefix+"data"))
	volumeTestFile(t, filepath.Join(root, "local"), "keep")
	var probes []string
	c.testProbeRunner = func(_ context.Context, path string) (bool, error) {
		probes = append(probes, path)
		if len(probes) == 1 {
			return false, errors.New("unknown mount status")
		}
		return false, nil
	}
	c.unmountAndRemoveDir(t.Context(), root+"/../unowned")
	c.unmountAndRemoveDir(t.Context(), root)
	if !slices.Equal(probes, []string{root}) {
		t.Fatalf("unexpected probes: %q", probes)
	}
	if _, err := os.Stat(root); err != nil {
		t.Fatalf("inconclusive probe moved the directory: %v", err)
	}
	c.unmountAndRemoveDir(t.Context(), root)
	c.unmountAndRemoveDir(t.Context(), root) // Already gone on a stale scan.
	paths, err := filepath.Glob(filepath.Join(base, "garbage-*-data"))
	if err != nil || len(paths) != 1 {
		t.Fatalf("expected one quarantined directory, got %q, %v", paths, err)
	}
	if data, err := os.ReadFile(filepath.Join(paths[0], "local")); err != nil || string(data) != "keep" {
		t.Fatalf("quarantined contents = %q, %v", data, err)
	}
}
