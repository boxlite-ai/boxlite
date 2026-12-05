// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"context"
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/boxlite-ai/runner/pkg/api/dto"
)

func TestCloudSubPathSyntaxIsValidatedBeforeBackendPreparation(t *testing.T) {
	base := t.TempDir()
	useVolumeMountBasePath(t, base)
	c := filestoreTestClient(t)
	fake := installFakeFilestoreMounts(t, c)
	firstVolume := dto.VolumeDTO{
		VolumeId:  "vol-1",
		MountPath: "/data",
		Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"},
	}
	invalid := "team/../backend"
	secondVolume := dto.VolumeDTO{
		VolumeId:  "vol-2",
		MountPath: "/other",
		Subpath:   &invalid,
		Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"},
	}

	_, err := c.getVolumeMounts(context.Background(), "box1", []dto.VolumeDTO{firstVolume, secondVolume})
	if err == nil || !strings.Contains(err.Error(), "VOLUME_SUBPATH_INVALID") {
		t.Fatalf("getVolumeMounts error = %v, want VOLUME_SUBPATH_INVALID", err)
	}
	if fake.mounts.Load() != 0 {
		t.Fatalf("mount command ran %d times; syntax validation must precede backend preparation", fake.mounts.Load())
	}
	if _, err := os.Stat(filepath.Join(base, filestoreMountPrefix+"ml-scratch")); !os.IsNotExist(err) {
		t.Fatalf("backend root existed after syntax rejection (stat err: %v)", err)
	}
}

func TestCloudSubPathSyntaxAllowsPlainDotDotInsideNames(t *testing.T) {
	for _, subpath := range []string{"", "foo..bar", "team/backend", strings.Repeat("a", 255)} {
		if err := validateCloudSubPath(subpath); err != nil {
			t.Fatalf("validateCloudSubPath(%q) = %v, want nil", subpath, err)
		}
	}
	for _, subpath := range []string{
		"/team", ".", "..", "team/..", "a//b", "a\x00b", "team/../backend", strings.Repeat("a", 256),
	} {
		if err := validateCloudSubPath(subpath); err == nil {
			t.Fatalf("validateCloudSubPath(%q) = nil, want an error", subpath)
		}
	}
}

func TestNormalizeLegacySubPathKeepsOldJoinTarget(t *testing.T) {
	for input, want := range map[string]string{
		"team/backend/": "team/backend",
		"a/./b":         "a/b",
		"./team":        "team",
		"team/.":        "team",
		".":             "",
		"./":            "",
	} {
		got := normalizeLegacySubPath(ptrTo(input))
		if got == nil || *got != want {
			t.Fatalf("normalizeLegacySubPath(%q) = %#v, want %q", input, got, want)
		}
	}

	for _, input := range []string{"a//", "a//b", "team/../backend", "/team"} {
		if got := normalizeLegacySubPath(ptrTo(input)); got == nil || *got != input {
			t.Fatalf("normalizeLegacySubPath(%q) = %#v, want unchanged for later validation", input, got)
		}
	}
	if got := normalizeLegacySubPath(nil); got != nil {
		t.Fatalf("normalizeLegacySubPath(nil) = %#v, want nil", got)
	}
}

func TestRecoveryPreflightNormalizesLegacyTrailingSlash(t *testing.T) {
	ctx := context.Background()
	base := t.TempDir()
	useVolumeMountBasePath(t, base)
	root := filepath.Join(base, filestoreMountPrefix+"ml-scratch")
	subdir := filepath.Join(root, "team", "backend")
	if err := os.MkdirAll(subdir, 0755); err != nil {
		t.Fatal(err)
	}

	c := filestoreTestClient(t)
	installFakeFilestoreMounts(t, c)
	legacy := "team/backend/"
	volume := dto.VolumeDTO{
		VolumeId:  "vol-1",
		MountPath: "/data",
		Subpath:   &legacy,
		Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"},
	}

	if err := c.preflightRecoveryVolumes(ctx, []dto.VolumeDTO{volume}); err != nil {
		t.Fatalf("legacy trailing-slash recovery preflight failed: %v", err)
	}
}

func TestObjectStorageVolumePlansMountAtRootWithoutHostJoin(t *testing.T) {
	ctx := context.Background()
	base := t.TempDir()
	useVolumeMountBasePath(t, base)
	c := filestoreTestClient(t)
	installFakeMountpoint(t, 1 /* not mounted */)
	c.testMountRunner = func(*exec.Cmd) error { return nil }
	c.testProbeRunner = func(context.Context, string) (bool, error) { return true, nil }
	wantRoot := filepath.Join(base, volumeMountPrefix+"vol-1")
	if err := os.MkdirAll(wantRoot, 0755); err != nil {
		t.Fatal(err)
	}
	legacy := "team/./backend/"

	mounts, err := c.getVolumeMounts(ctx, "box1", []dto.VolumeDTO{{
		VolumeId:  "vol-1",
		MountPath: "/data",
		Subpath:   &legacy,
	}})
	if err != nil {
		t.Fatalf("getVolumeMounts failed: %v", err)
	}
	if len(mounts) != 1 {
		t.Fatalf("mounts = %#v, want one object-storage mount", mounts)
	}
	if mounts[0].hostPath != wantRoot || mounts[0].subPath != "team/backend" || mounts[0].readOnly {
		t.Fatalf("mount = %#v, want hostPath=%q subPath=%q readOnly=false", mounts[0], wantRoot, "team/backend")
	}
	if _, err := os.Stat(filepath.Join(wantRoot, "team/backend")); !os.IsNotExist(err) {
		t.Fatalf("host-side subpath was created or inspected successfully (stat err: %v)", err)
	}
}

func TestFuseMountPointInspectionIsBounded(t *testing.T) {
	oldTimeout := volumeProbeTimeout
	oldLstat := lstatPath
	t.Cleanup(func() {
		volumeProbeTimeout = oldTimeout
		lstatPath = oldLstat
	})
	volumeProbeTimeout = 10 * time.Millisecond
	lstatPath = func(string) (os.FileInfo, error) {
		time.Sleep(50 * time.Millisecond)
		return os.Stat("/definitely-not-inspected")
	}

	c := filestoreTestClient(t)
	err := c.ensureVolumeFuseMounted(context.Background(), "wedged", filepath.Join(t.TempDir(), "wedged"))
	if err == nil || !strings.Contains(err.Error(), "VOLUME_PROBE_TIMEOUT") {
		t.Fatalf("ensureVolumeFuseMounted error = %v, want VOLUME_PROBE_TIMEOUT", err)
	}
	if !c.volumeMutexFor("wedged").TryLock() {
		t.Fatal("volume mutex stayed locked after the bounded probe timed out")
	}
	c.volumeMutexFor("wedged").Unlock()
}

func TestFilestoreMountRootInspectionIsBounded(t *testing.T) {
	oldTimeout := volumeProbeTimeout
	oldLstat := lstatPath
	t.Cleanup(func() {
		volumeProbeTimeout = oldTimeout
		lstatPath = oldLstat
	})
	volumeProbeTimeout = 10 * time.Millisecond
	lstatPath = func(string) (os.FileInfo, error) {
		time.Sleep(50 * time.Millisecond)
		return os.Stat("/definitely-not-inspected")
	}

	c := filestoreTestClient(t)
	ref := &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"}
	err := c.ensureFilestoreMounted(
		context.Background(),
		ref,
		filepath.Join(t.TempDir(), "wedged"),
		filestoreMountPrefix+"ml-scratch",
	)
	if err == nil || !strings.Contains(err.Error(), "VOLUME_PROBE_TIMEOUT") {
		t.Fatalf("ensureFilestoreMounted error = %v, want VOLUME_PROBE_TIMEOUT", err)
	}
	key := filestoreMountPrefix + "ml-scratch"
	if !c.volumeMutexFor(key).TryLock() {
		t.Fatal("instance mutex stayed locked after the bounded probe timed out")
	}
	c.volumeMutexFor(key).Unlock()
}

func TestLstatBoundedTimesOutWedgedCloudPath(t *testing.T) {
	oldTimeout := volumeProbeTimeout
	oldLstat := lstatPath
	t.Cleanup(func() {
		volumeProbeTimeout = oldTimeout
		lstatPath = oldLstat
	})
	volumeProbeTimeout = 10 * time.Millisecond
	lstatPath = func(string) (os.FileInfo, error) {
		time.Sleep(50 * time.Millisecond)
		return os.Stat("/definitely-not-inspected")
	}

	_, err := lstatBounded(context.Background(), "/mnt/wedged-cloud")
	if err == nil || !strings.Contains(err.Error(), "VOLUME_PROBE_TIMEOUT") {
		t.Fatalf("lstatBounded error = %v, want VOLUME_PROBE_TIMEOUT", err)
	}
}

func TestCloudVolumeRootRejectsSymlinkAndFile(t *testing.T) {
	ctx := context.Background()
	base := t.TempDir()
	real := filepath.Join(base, "real")
	if err := os.Mkdir(real, 0755); err != nil {
		t.Fatal(err)
	}
	link := filepath.Join(base, "link")
	if err := os.Symlink(real, link); err != nil {
		t.Fatal(err)
	}
	file := filepath.Join(base, "file")
	if err := os.WriteFile(file, []byte("data"), 0644); err != nil {
		t.Fatal(err)
	}

	if err := ensureCloudVolumeRoot(ctx, real, "volume root"); err != nil {
		t.Fatalf("real directory rejected: %v", err)
	}
	for _, path := range []string{link, file, filepath.Join(base, "missing")} {
		err := ensureCloudVolumeRoot(ctx, path, "volume root")
		if err == nil {
			t.Fatalf("ensureCloudVolumeRoot(%q) = nil, want an error", path)
		}
		if !strings.Contains(err.Error(), "VOLUME_ROOT_") {
			t.Fatalf("ensureCloudVolumeRoot(%q) = %v, want a stable volume error", path, err)
		}
	}
}

func TestReadOnlyFilestoreVolumeRootIsNotCreatedOrChanged(t *testing.T) {
	ctx := context.Background()
	base := t.TempDir()
	useVolumeMountBasePath(t, base)
	c := filestoreTestClient(t)
	installFakeFilestoreMounts(t, c)
	prepareCalls := 0
	c.prepareRunner = func(string) error {
		prepareCalls++
		return errors.New("read-only preparation must not run")
	}

	_, err := c.getVolumeMounts(ctx, "box1", []dto.VolumeDTO{{
		VolumeId:  "vol-1",
		MountPath: "/data",
		ReadOnly:  true,
		Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"},
	}})
	if err == nil || !strings.Contains(err.Error(), "VOLUME_SUBPATH_NOT_FOUND") {
		t.Fatalf("getVolumeMounts error = %v, want VOLUME_SUBPATH_NOT_FOUND", err)
	}
	if prepareCalls != 0 {
		t.Fatalf("prepare ran %d times; read-only must not create or chmod the root", prepareCalls)
	}
	if _, err := os.Stat(filepath.Join(base, filestoreMountPrefix+"ml-scratch", "vol-1")); !os.IsNotExist(err) {
		t.Fatalf("read-only Filestore volume root was created (stat err: %v)", err)
	}
}

func TestReadOnlyFilestoreExistingRootKeepsModeAndContent(t *testing.T) {
	ctx := context.Background()
	base := t.TempDir()
	useVolumeMountBasePath(t, base)

	root := filepath.Join(base, filestoreMountPrefix+"ml-scratch")
	dataDir := filestoreDataDir(root, "vol-1")
	if err := os.MkdirAll(dataDir, 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dataDir, "marker"), []byte("unchanged"), 0600); err != nil {
		t.Fatal(err)
	}

	c := filestoreTestClient(t)
	installFakeFilestoreMounts(t, c)
	prepareCalls := 0
	c.prepareRunner = func(string) error {
		prepareCalls++
		return errors.New("read-only preparation must not run")
	}

	mounts, err := c.getVolumeMounts(ctx, "box1", []dto.VolumeDTO{{
		VolumeId:  "vol-1",
		MountPath: "/data",
		ReadOnly:  true,
		Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"},
	}})
	if err != nil {
		t.Fatalf("getVolumeMounts failed: %v", err)
	}
	if len(mounts) != 1 || !mounts[0].readOnly {
		t.Fatalf("mounts = %#v, want one read-only mount", mounts)
	}
	if prepareCalls != 0 {
		t.Fatalf("read-only mount ran the RW volume preparation callback %d times", prepareCalls)
	}

	info, err := os.Stat(dataDir)
	if err != nil {
		t.Fatal(err)
	}
	if info.Mode().Perm() != 0700 {
		t.Fatalf("read-only mount changed data directory mode: got %o, want 700", info.Mode().Perm())
	}
	data, err := os.ReadFile(filepath.Join(dataDir, "marker"))
	if err != nil {
		t.Fatal(err)
	}
	if string(data) != "unchanged" {
		t.Fatalf("read-only mount changed content: %q", data)
	}
}

func TestRecoveryPreflightRejectsReadOnlyFilestoreMissingRoot(t *testing.T) {
	ctx := context.Background()
	base := t.TempDir()
	useVolumeMountBasePath(t, base)

	c := filestoreTestClient(t)
	installFakeFilestoreMounts(t, c)
	readonly := true
	volume := dto.VolumeDTO{
		VolumeId:  "vol-1",
		MountPath: "/data",
		ReadOnly:  readonly,
		Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"},
	}

	err := c.preflightRecoveryVolumes(ctx, []dto.VolumeDTO{volume})
	if err == nil || !strings.Contains(err.Error(), "VOLUME_SUBPATH_NOT_FOUND") {
		t.Fatalf("preflight error = %v, want VOLUME_SUBPATH_NOT_FOUND", err)
	}
}

func TestRecoveryPreflightAllowsRWMissingSubpath(t *testing.T) {
	ctx := context.Background()
	base := t.TempDir()
	useVolumeMountBasePath(t, base)

	c := filestoreTestClient(t)
	installFakeFilestoreMounts(t, c)
	subpath := "team/backend"
	volume := dto.VolumeDTO{
		VolumeId:  "vol-1",
		MountPath: "/data",
		Subpath:   &subpath,
		Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"},
	}

	if err := c.preflightRecoveryVolumes(ctx, []dto.VolumeDTO{volume}); err != nil {
		t.Fatalf("RW missing subpath should be allowed before Create: %v", err)
	}
}

func TestFilestoreMountRootRejectsSymlink(t *testing.T) {
	ctx := context.Background()
	base := t.TempDir()
	useVolumeMountBasePath(t, base)
	real := filepath.Join(base, "real")
	if err := os.Mkdir(real, 0755); err != nil {
		t.Fatal(err)
	}
	root := filepath.Join(base, filestoreMountPrefix+"ml-scratch")
	if err := os.Symlink(real, root); err != nil {
		t.Fatal(err)
	}

	c := filestoreTestClient(t)
	fake := installFakeFilestoreMounts(t, c)
	ref := &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"}
	err := c.ensureFilestoreMounted(ctx, ref, root, filestoreMountPrefix+"ml-scratch")
	if err == nil || !strings.Contains(err.Error(), "VOLUME_ROOT_INVALID") {
		t.Fatalf("ensureFilestoreMounted error = %v, want VOLUME_ROOT_INVALID", err)
	}
	if fake.mounts.Load() != 0 {
		t.Fatalf("mount command ran %d times; symlink root must be rejected before mount", fake.mounts.Load())
	}
}

// preflightVolumeSubPath is the recovery-side gate for both backends: it must
// accept what Create can serve (existing chains, RW-deferred components) and
// fail closed with the stable volume errors on everything else — missing
// read-only roots, file or symlink components — without following links.
func TestPreflightVolumeSubPathFailsClosedWithoutFollowingLinks(t *testing.T) {
	ctx := context.Background()
	root := t.TempDir()
	if err := os.MkdirAll(filepath.Join(root, "team", "backend"), 0755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, "team", "marker"), []byte("data"), 0644); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(root, filepath.Join(root, "team", "link")); err != nil {
		t.Fatal(err)
	}
	fileRoot := filepath.Join(root, "team", "marker")

	t.Run("existing root and full chain are accepted", func(t *testing.T) {
		for _, readOnly := range []bool{false, true} {
			if err := preflightVolumeSubPath(ctx, root, "", readOnly); err != nil {
				t.Fatalf("empty subpath on a real root (readOnly=%v): %v", readOnly, err)
			}
			if err := preflightVolumeSubPath(ctx, root, "team/backend", readOnly); err != nil {
				t.Fatalf("existing chain (readOnly=%v): %v", readOnly, err)
			}
		}
	})

	t.Run("missing root fails closed for read-only and RW alike", func(t *testing.T) {
		missing := filepath.Join(root, "absent")
		err := preflightVolumeSubPath(ctx, missing, "", true)
		if err == nil || !strings.Contains(err.Error(), "VOLUME_SUBPATH_NOT_FOUND") {
			t.Fatalf("missing read-only root error = %v, want VOLUME_SUBPATH_NOT_FOUND", err)
		}
		err = preflightVolumeSubPath(ctx, missing, "", false)
		if err == nil || !strings.Contains(err.Error(), "VOLUME_ROOT_INVALID") {
			t.Fatalf("missing RW root error = %v, want VOLUME_ROOT_INVALID", err)
		}
	})

	t.Run("file root is rejected", func(t *testing.T) {
		err := preflightVolumeSubPath(ctx, fileRoot, "", false)
		if err == nil || !strings.Contains(err.Error(), "VOLUME_ROOT_INVALID") {
			t.Fatalf("file root error = %v, want VOLUME_ROOT_INVALID", err)
		}
	})

	t.Run("missing component defers to Create only for RW", func(t *testing.T) {
		if err := preflightVolumeSubPath(ctx, root, "team/absent", false); err != nil {
			t.Fatalf("RW missing subpath must defer to Create: %v", err)
		}
		err := preflightVolumeSubPath(ctx, root, "team/absent", true)
		if err == nil || !strings.Contains(err.Error(), "VOLUME_SUBPATH_NOT_FOUND") {
			t.Fatalf("read-only missing subpath error = %v, want VOLUME_SUBPATH_NOT_FOUND", err)
		}
	})

	t.Run("file and symlink components are rejected", func(t *testing.T) {
		err := preflightVolumeSubPath(ctx, root, "team/marker", true)
		if err == nil || !strings.Contains(err.Error(), "VOLUME_SUBPATH_INVALID") {
			t.Fatalf("file component error = %v, want VOLUME_SUBPATH_INVALID", err)
		}
		err = preflightVolumeSubPath(ctx, root, "team/link/deeper", false)
		if err == nil || !strings.Contains(err.Error(), "VOLUME_SUBPATH_INVALID") {
			t.Fatalf("symlink component error = %v, want VOLUME_SUBPATH_INVALID", err)
		}
	})
}

// preflight mount checks must fail closed before any mount command runs: a
// file or symlink at the mount point can never become a volume boundary, and
// an incomplete filestore target has no address to mount from.
func TestEnsureVolumeMountPreflightChecksFailBeforeMounting(t *testing.T) {
	ctx := context.Background()
	base := t.TempDir()
	useVolumeMountBasePath(t, base)
	c := filestoreTestClient(t)

	t.Run("fuse mount point rejects a regular file", func(t *testing.T) {
		file := filepath.Join(base, "mount-file")
		if err := os.WriteFile(file, []byte("data"), 0644); err != nil {
			t.Fatal(err)
		}
		err := c.ensureVolumeFuseMounted(ctx, "vol-1", file)
		if err == nil || !strings.Contains(err.Error(), "VOLUME_SUBPATH_INVALID") {
			t.Fatalf("file mount point error = %v, want VOLUME_SUBPATH_INVALID", err)
		}
	})

	t.Run("fuse mount point rejects a symlink up front", func(t *testing.T) {
		real := filepath.Join(base, "real-dir")
		if err := os.Mkdir(real, 0755); err != nil {
			t.Fatal(err)
		}
		link := filepath.Join(base, "mount-link")
		if err := os.Symlink(real, link); err != nil {
			t.Fatal(err)
		}

		err := c.ensureVolumeFuseMounted(ctx, "vol-1", link)
		if err == nil || !strings.Contains(err.Error(), "VOLUME_SUBPATH_INVALID") {
			t.Fatalf("symlink mount point error = %v, want VOLUME_SUBPATH_INVALID", err)
		}
	})

	t.Run("fuse mount point rejects an uninspectable path", func(t *testing.T) {
		// A mount point beneath a regular file makes lstat fail with ENOTDIR,
		// which is not IsNotExist: the flow must report it as an invalid root
		// rather than treat the path as absent and create it.
		file := filepath.Join(base, "mount-file")
		if err := os.WriteFile(file, []byte("data"), 0644); err != nil {
			t.Fatal(err)
		}

		err := c.ensureVolumeFuseMounted(ctx, "vol-1", filepath.Join(file, "mount"))
		if err == nil || !strings.Contains(err.Error(), "VOLUME_ROOT_INVALID") {
			t.Fatalf("uninspectable mount point error = %v, want VOLUME_ROOT_INVALID", err)
		}
	})

	t.Run("filestore target requires server and export", func(t *testing.T) {
		instance := "ml-scratch"
		err := c.ensureFilestoreMounted(ctx, &dto.FilestoreRef{Instance: instance, Export: "/vol1"}, filepath.Join(base, "nfs-root"), filestoreMountPrefix+instance)
		if err == nil || !strings.Contains(err.Error(), instance) {
			t.Fatalf("missing server error = %v, want an error naming the instance", err)
		}
		err = c.ensureFilestoreMounted(ctx, &dto.FilestoreRef{Instance: instance, Server: "10.0.0.7"}, filepath.Join(base, "nfs-root"), filestoreMountPrefix+instance)
		if err == nil || !strings.Contains(err.Error(), instance) {
			t.Fatalf("missing export error = %v, want an error naming the instance", err)
		}
		if err := validateFilestoreTarget(&dto.FilestoreRef{Instance: instance, Server: "10.0.0.7", Export: "/vol1"}); err != nil {
			t.Fatalf("complete target rejected: %v", err)
		}
	})
}

func ptrTo(value string) *string { return &value }
