// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync"
	"syscall"
	"testing"
	"time"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/containerd/errdefs"
)

func TestClassifyMountStartError(t *testing.T) {
	const prefix = "resolve managed volume sub_path: "
	const missing = "VOLUME_SUBPATH_NOT_FOUND"
	const invalid = "VOLUME_SUBPATH_INVALID"
	for _, tc := range []struct {
		name string
		code boxlite.ErrorCode
		msg  string
		want string
	}{
		{"missing", boxlite.ErrNotFound, prefix + missing, missing},
		{"invalid", boxlite.ErrInvalidArgument, prefix + invalid, invalid},
		{"missing image", boxlite.ErrNotFound, "image missing", ""},
		{"unrelated context", boxlite.ErrNotFound, missing, ""},
		{"wrong kind", boxlite.ErrInvalidArgument, prefix + missing, ""},
		{"unknown diagnostic", boxlite.ErrNotFound, prefix + "OTHER", ""},
	} {
		t.Run(tc.name, func(t *testing.T) {
			err := fmt.Errorf("start: %w", &boxlite.Error{Code: tc.code, Message: tc.msg + ": /private/path"})
			got := classifyMountStartError(err)
			if tc.want == "" {
				if got != err {
					t.Fatalf("unexpected reclassification: %v", got)
				}
				return
			}
			if !errdefs.IsInvalidArgument(got) || !strings.Contains(got.Error(), tc.want) || strings.Contains(got.Error(), "/private") {
				t.Fatalf("expected sanitized invalid argument %s, got %v", tc.want, got)
			}
		})
	}
}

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
	if !errdefs.IsInvalidArgument(err) || !strings.Contains(err.Error(), "VOLUME_SUBPATH_NOT_FOUND") {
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

	subpath := "missing/child"
	volume := dto.VolumeDTO{
		VolumeId:  "vol-1",
		MountPath: "/data",
		ReadOnly:  true,
		Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"},
	}
	child := volume
	child.MountPath, child.Subpath = "/child", &subpath
	mounts, err := c.getVolumeMounts(ctx, "box1", []dto.VolumeDTO{volume, child})
	if err != nil {
		t.Fatalf("getVolumeMounts failed: %v", err)
	}
	if len(mounts) != 2 || !mounts[0].readOnly || mounts[0].subPath != "" ||
		!mounts[1].readOnly || mounts[1].subPath != subpath || mounts[1].hostPath != dataDir {
		t.Fatalf("mounts = %#v, want read-only root and child", mounts)
	}
	if _, err := os.Stat(filepath.Join(dataDir, "missing")); !os.IsNotExist(err) {
		t.Fatalf("read-only mount touched the missing subtree: %v", err)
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

	t.Run("uninspectable component fails closed", func(t *testing.T) {
		interceptLstat(t, func(string, int) error { return syscall.EACCES })
		err := preflightVolumeSubPath(ctx, root, "team/backend", false)
		if err == nil || !strings.Contains(err.Error(), "VOLUME_SUBPATH_INVALID") || !strings.Contains(err.Error(), "cannot inspect") {
			t.Fatalf("uninspectable component error = %v, want VOLUME_SUBPATH_INVALID cannot inspect", err)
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

// interceptLstat routes every bounded lstat through fn first: a non-nil result
// is reported as an uninspectable path, nil delegates to the real lstat. attempt
// counts the probes of that path, so a test can let a check pass and act on the
// re-check that follows it. fn runs on the probe goroutine.
func interceptLstat(t *testing.T, fn func(path string, attempt int) error) {
	t.Helper()
	old := lstatPath
	t.Cleanup(func() { lstatPath = old })
	var mu sync.Mutex
	attempts := make(map[string]int)
	lstatPath = func(path string) (os.FileInfo, error) {
		mu.Lock()
		attempts[path]++
		attempt := attempts[path]
		mu.Unlock()
		if err := fn(path, attempt); err != nil {
			return nil, &os.PathError{Op: "lstat", Path: path, Err: err}
		}
		return os.Lstat(path)
	}
}

// The object-storage half of the recovery preflight shares the filestore
// contract: an existing root and subpath are accepted, a missing read-only root
// or subpath fails closed before the old Box is destroyed, a read-write one
// defers creation to Create, and a malformed entry is refused before any backend
// is touched.
func TestRecoveryPreflightObjectStorageVolumes(t *testing.T) {
	ctx := context.Background()
	base := t.TempDir()
	useVolumeMountBasePath(t, base)
	c := filestoreTestClient(t)
	installFakeMountpoint(t, 1 /* not mounted */)
	c.testMountRunner = func(*exec.Cmd) error { return nil }
	c.testProbeRunner = func(context.Context, string) (bool, error) { return true, nil }
	if err := os.MkdirAll(filepath.Join(base, volumeMountPrefix+"vol-1", "team", "backend"), 0755); err != nil {
		t.Fatal(err)
	}
	volume := func(id, subpath string, readOnly bool) dto.VolumeDTO {
		vol := dto.VolumeDTO{VolumeId: id, MountPath: "/data", ReadOnly: readOnly}
		if subpath != "" {
			vol.Subpath = ptrTo(subpath)
		}
		return vol
	}
	preflight := func(vol dto.VolumeDTO) error {
		return c.preflightRecoveryVolumes(ctx, []dto.VolumeDTO{vol})
	}

	t.Run("existing root and subpath are accepted", func(t *testing.T) {
		for _, vol := range []dto.VolumeDTO{
			volume("vol-1", "", false),
			volume("vol-1", "", true),
			volume("vol-1", "team/backend", true),
		} {
			if err := preflight(vol); err != nil {
				t.Fatalf("preflight rejected readOnly=%v: %v", vol.ReadOnly, err)
			}
		}
	})

	t.Run("missing subpath fails closed for read-only and defers for read-write", func(t *testing.T) {
		if err := preflight(volume("vol-1", "team/absent", false)); err != nil {
			t.Fatalf("read-write missing subpath must defer to Create: %v", err)
		}
		err := preflight(volume("vol-1", "team/absent", true))
		if err == nil || !strings.Contains(err.Error(), "VOLUME_SUBPATH_NOT_FOUND") {
			t.Fatalf("read-only missing subpath error = %v, want VOLUME_SUBPATH_NOT_FOUND", err)
		}
	})

	t.Run("mounted verdict without a root directory fails closed", func(t *testing.T) {
		err := preflight(volume("vol-2", "", false))
		if err == nil || !strings.Contains(err.Error(), "VOLUME_ROOT_NOT_FOUND") {
			t.Fatalf("missing root error = %v, want VOLUME_ROOT_NOT_FOUND", err)
		}
	})

	t.Run("mount point that is a regular file is refused", func(t *testing.T) {
		mountPath := filepath.Join(base, volumeMountPrefix+"vol-3")
		if err := os.WriteFile(mountPath, []byte("not a directory"), 0644); err != nil {
			t.Fatal(err)
		}
		err := preflight(volume("vol-3", "", false))
		if err == nil || !strings.Contains(err.Error(), "VOLUME_SUBPATH_INVALID") || !strings.Contains(err.Error(), "mount point") {
			t.Fatalf("file mount point error = %v, want VOLUME_SUBPATH_INVALID naming the mount point", err)
		}
	})

	t.Run("uninspectable root fails closed", func(t *testing.T) {
		// The mount-point probe passes; the root inspection right after it is
		// the one that cannot answer.
		root := filepath.Join(base, volumeMountPrefix+"vol-1")
		interceptLstat(t, func(path string, attempt int) error {
			if path == root && attempt > 1 {
				return syscall.EACCES
			}
			return nil
		})
		err := preflight(volume("vol-1", "", false))
		if err == nil || !strings.Contains(err.Error(), "VOLUME_ROOT_INVALID") || !strings.Contains(err.Error(), "cannot inspect") {
			t.Fatalf("uninspectable root error = %v, want VOLUME_ROOT_INVALID cannot inspect", err)
		}
	})

	t.Run("malformed entries are refused before any backend is touched", func(t *testing.T) {
		err := preflight(volume("vol-1", "/absolute", false))
		if err == nil || !strings.Contains(err.Error(), "VOLUME_SUBPATH_INVALID") {
			t.Fatalf("absolute subpath error = %v, want VOLUME_SUBPATH_INVALID", err)
		}
		err = preflight(volume("../vol-1", "", false))
		if err == nil || !strings.Contains(err.Error(), "invalid volume id") {
			t.Fatalf("traversal volume id error = %v, want an invalid volume id error", err)
		}
		// The shared pass must refuse every id the filesystem sinks refuse
		// (SafePathElement): recovery must not reach Destroy over an id
		// Create will refuse at mount time.
		err = preflight(volume("_legacy", "", false))
		if err == nil || !strings.Contains(err.Error(), "invalid volume id") {
			t.Fatalf("sink-invalid volume id error = %v, want an invalid volume id error", err)
		}
	})
}

// The recovery preflight validates every volume through the shared shape pass
// before any mount work: a bad trailing volume must not cost earlier volumes
// backend mounts, matching getVolumeMounts' validate-then-mount posture and
// keeping a rejected recovery from costing the old Box anything.
func TestRecoveryPreflightRejectsABadVolumeBeforeAnyMounting(t *testing.T) {
	ctx := context.Background()
	base := t.TempDir()
	useVolumeMountBasePath(t, base)

	t.Run("object storage backend", func(t *testing.T) {
		c := filestoreTestClient(t)
		installFakeMountpoint(t, 1 /* not mounted */)
		mountCommands := 0
		c.testMountRunner = func(*exec.Cmd) error {
			mountCommands++
			return nil
		}
		c.testProbeRunner = func(context.Context, string) (bool, error) { return true, nil }
		if err := os.MkdirAll(filepath.Join(base, volumeMountPrefix+"vol-1"), 0755); err != nil {
			t.Fatal(err)
		}

		err := c.preflightRecoveryVolumes(ctx, []dto.VolumeDTO{
			{VolumeId: "vol-1", MountPath: "/data"},
			{VolumeId: "../escape", MountPath: "/data"},
		})
		if err == nil || !strings.Contains(err.Error(), "invalid volume id") {
			t.Fatalf("preflight error = %v, want an invalid volume id error", err)
		}
		if mountCommands != 0 {
			t.Fatalf("fuse mount commands ran %d times; a bad trailing volume must not mount earlier volumes", mountCommands)
		}
	})

	t.Run("filestore backend", func(t *testing.T) {
		c := filestoreTestClient(t)
		fake := installFakeFilestoreMounts(t, c)
		ref := &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"}
		invalidSubpath := "/absolute"

		err := c.preflightRecoveryVolumes(ctx, []dto.VolumeDTO{
			{VolumeId: "vol-1", MountPath: "/data", Filestore: ref},
			{VolumeId: "vol-2", MountPath: "/data", Subpath: &invalidSubpath, Filestore: ref},
		})
		if err == nil || !strings.Contains(err.Error(), "VOLUME_SUBPATH_INVALID") {
			t.Fatalf("preflight error = %v, want VOLUME_SUBPATH_INVALID", err)
		}
		if fake.mounts.Load() != 0 {
			t.Fatalf("filestore mount command ran %d times; a bad trailing volume must not mount earlier volumes", fake.mounts.Load())
		}
		if _, err := os.Stat(filepath.Join(base, filestoreMountPrefix+"ml-scratch")); !os.IsNotExist(err) {
			t.Fatalf("backend root existed after the rejection (stat err: %v)", err)
		}
	})
}

// An identifier that Create refuses at mount time (SafePathElement) must be
// refused by the shared shape pass before recovery destroys the old Box. The
// client here has no runtime: a request that got past the preflight would
// panic in Destroy, so a panic here is the sound of the box being destroyed.
func TestRecoverRejectsUnsafeVolumeIdBeforeDestroy(t *testing.T) {
	disabled := false
	err := (&Client{logger: slog.Default()}).RecoverBox(context.Background(), "box-1", dto.RecoverBoxDTO{
		OsUser:          "root",
		OutboundEnabled: &disabled,
		Volumes:         []dto.VolumeDTO{{VolumeId: "_legacy", MountPath: "/data"}},
	})
	if err == nil || !strings.Contains(err.Error(), "invalid volume id") {
		t.Fatalf("RecoverBox() error = %v, want an invalid volume id error", err)
	}
}

// A filestore data directory that exists but is not a directory fails closed
// with the stable volume error, both when the mount is prepared and when the
// recovery preflight checks it, and nothing is written: preparation never runs
// and the directory is left as found.
func TestFilestoreVolumeRootFailsClosedWhenNotADirectory(t *testing.T) {
	ctx := context.Background()
	base := t.TempDir()
	useVolumeMountBasePath(t, base)
	root := filepath.Join(base, filestoreMountPrefix+"ml-scratch")
	dataDir := filestoreDataDir(root, "vol-1")
	if err := os.MkdirAll(root, 0755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(dataDir, []byte("not a directory"), 0644); err != nil {
		t.Fatal(err)
	}
	c := filestoreTestClient(t)
	installFakeFilestoreMounts(t, c)
	prepareCalls := 0
	c.prepareRunner = func(string) error {
		prepareCalls++
		return errors.New("preparation must not run")
	}
	volume := dto.VolumeDTO{
		VolumeId:  "vol-1",
		MountPath: "/data",
		Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"},
	}

	_, err := c.getVolumeMounts(ctx, "box1", []dto.VolumeDTO{volume})
	if err == nil || !strings.Contains(err.Error(), "VOLUME_SUBPATH_INVALID") || !strings.Contains(err.Error(), "not a directory") {
		t.Fatalf("getVolumeMounts error = %v, want VOLUME_SUBPATH_INVALID not a directory", err)
	}
	err = c.preflightRecoveryVolumes(ctx, []dto.VolumeDTO{volume})
	if err == nil || !strings.Contains(err.Error(), "VOLUME_ROOT_INVALID") || !strings.Contains(err.Error(), "not a directory") {
		t.Fatalf("preflight error = %v, want VOLUME_ROOT_INVALID not a directory", err)
	}
	if prepareCalls != 0 {
		t.Fatalf("prepare ran %d times; a non-directory root must fail before preparation", prepareCalls)
	}
	info, err := os.Lstat(dataDir)
	if err != nil || info.IsDir() {
		t.Fatalf("data directory changed (info=%v err=%v)", info, err)
	}
}

// A filestore data directory that cannot be inspected fails closed the same
// way: an inconclusive lstat is never treated as absent, so it can neither
// become a read-write directory nor pass a read-only mount.
func TestFilestoreVolumeRootFailsClosedWhenUninspectable(t *testing.T) {
	ctx := context.Background()
	base := t.TempDir()
	useVolumeMountBasePath(t, base)
	c := filestoreTestClient(t)
	installFakeFilestoreMounts(t, c)
	dataDir := filestoreDataDir(filepath.Join(base, filestoreMountPrefix+"ml-scratch"), "vol-1")
	interceptLstat(t, func(path string, _ int) error {
		if path == dataDir {
			return syscall.EACCES
		}
		return nil
	})
	volume := dto.VolumeDTO{
		VolumeId:  "vol-1",
		MountPath: "/data",
		Subpath:   ptrTo("team/backend"),
		Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"},
	}

	_, err := c.getVolumeMounts(ctx, "box1", []dto.VolumeDTO{volume})
	if err == nil || !strings.Contains(err.Error(), "VOLUME_SUBPATH_INVALID") || !strings.Contains(err.Error(), "cannot inspect") {
		t.Fatalf("getVolumeMounts error = %v, want VOLUME_SUBPATH_INVALID cannot inspect", err)
	}
	err = c.preflightRecoveryVolumes(ctx, []dto.VolumeDTO{volume})
	if err == nil || !strings.Contains(err.Error(), "VOLUME_ROOT_INVALID") || !strings.Contains(err.Error(), "cannot inspect") {
		t.Fatalf("preflight error = %v, want VOLUME_ROOT_INVALID cannot inspect", err)
	}
}

// The filestore half of the recovery preflight keeps the Create contract for a
// subpath and refuses an instance with an operation in flight or a mount root
// that is not a directory.
func TestRecoveryPreflightFilestoreSubpathAndRefusals(t *testing.T) {
	ctx := context.Background()
	base := t.TempDir()
	useVolumeMountBasePath(t, base)
	ref := &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"}
	dataDir := filestoreDataDir(filepath.Join(base, filestoreMountPrefix+"ml-scratch"), "vol-1")
	volume := func(subpath string, readOnly bool) dto.VolumeDTO {
		return dto.VolumeDTO{VolumeId: "vol-1", MountPath: "/data", Subpath: ptrTo(subpath), ReadOnly: readOnly, Filestore: ref}
	}

	t.Run("existing subpath is accepted and a missing read-only one fails closed", func(t *testing.T) {
		if err := os.MkdirAll(filepath.Join(dataDir, "team", "backend"), 0755); err != nil {
			t.Fatal(err)
		}
		c := filestoreTestClient(t)
		installFakeFilestoreMounts(t, c)
		if err := c.preflightRecoveryVolumes(ctx, []dto.VolumeDTO{volume("team/backend", true)}); err != nil {
			t.Fatalf("existing read-only subpath rejected: %v", err)
		}
		err := c.preflightRecoveryVolumes(ctx, []dto.VolumeDTO{volume("team/absent", true)})
		if err == nil || !strings.Contains(err.Error(), "VOLUME_SUBPATH_NOT_FOUND") {
			t.Fatalf("missing read-only subpath error = %v, want VOLUME_SUBPATH_NOT_FOUND", err)
		}
	})

	t.Run("instance with an operation in flight is refused", func(t *testing.T) {
		c := filestoreTestClient(t)
		installFakeFilestoreMounts(t, c)
		c.volumePending = map[string]int{filestoreMountPrefix + "ml-scratch": 1}
		err := c.preflightRecoveryVolumes(ctx, []dto.VolumeDTO{volume("", false)})
		if err == nil || !strings.Contains(err.Error(), "still in flight") {
			t.Fatalf("busy instance error = %v, want the in-flight refusal", err)
		}
	})

	t.Run("mount root that is a symlink is refused", func(t *testing.T) {
		base := t.TempDir()
		useVolumeMountBasePath(t, base)
		real := filepath.Join(base, "real")
		if err := os.Mkdir(real, 0755); err != nil {
			t.Fatal(err)
		}
		if err := os.Symlink(real, filepath.Join(base, filestoreMountPrefix+"ml-scratch")); err != nil {
			t.Fatal(err)
		}
		c := filestoreTestClient(t)
		fake := installFakeFilestoreMounts(t, c)
		err := c.preflightRecoveryVolumes(ctx, []dto.VolumeDTO{volume("", false)})
		if err == nil || !strings.Contains(err.Error(), "VOLUME_ROOT_INVALID") {
			t.Fatalf("symlink root error = %v, want VOLUME_ROOT_INVALID", err)
		}
		if fake.mounts.Load() != 0 {
			t.Fatalf("mount command ran %d times; a symlink root must be refused before mount", fake.mounts.Load())
		}
	})
}

// Between MkdirAll and the external mount command each mount root is inspected
// again: a path swapped for a symlink, or one that can no longer be inspected,
// must never become the mount target, and the directory Create just made is
// removed again.
func TestMountRootIsRecheckedAfterCreate(t *testing.T) {
	ctx := context.Background()
	base := t.TempDir()
	useVolumeMountBasePath(t, base)
	target := filepath.Join(base, "elsewhere")
	if err := os.Mkdir(target, 0755); err != nil {
		t.Fatal(err)
	}
	notMounted := func(context.Context, string) (bool, error) { return false, nil }
	assertCleanedUp := func(t *testing.T, path string) {
		t.Helper()
		if _, err := os.Lstat(path); !os.IsNotExist(err) {
			t.Fatalf("rejected mount root %s was left behind (lstat err: %v)", path, err)
		}
		if info, err := os.Stat(target); err != nil || !info.IsDir() {
			t.Fatalf("symlink target changed (info=%v err=%v)", info, err)
		}
	}

	t.Run("fuse mount point swapped for a symlink", func(t *testing.T) {
		c := filestoreTestClient(t)
		installFakeMountpoint(t, 1)
		c.testProbeRunner = notMounted
		mountPath := filepath.Join(base, "fuse-root")
		interceptLstat(t, func(path string, attempt int) error {
			if path != mountPath || attempt != 2 {
				return nil
			}
			if err := os.Remove(path); err != nil {
				return err
			}
			return os.Symlink(target, path)
		})
		err := c.ensureVolumeFuseMounted(ctx, "vol-1", mountPath)
		if err == nil || !strings.Contains(err.Error(), "VOLUME_ROOT_INVALID") || !strings.Contains(err.Error(), "symlink or not a directory") {
			t.Fatalf("swapped mount point error = %v, want VOLUME_ROOT_INVALID symlink or not a directory", err)
		}
		assertCleanedUp(t, mountPath)
	})

	t.Run("fuse mount point uninspectable on the re-check", func(t *testing.T) {
		c := filestoreTestClient(t)
		installFakeMountpoint(t, 1)
		c.testProbeRunner = notMounted
		mountPath := filepath.Join(base, "fuse-root")
		interceptLstat(t, func(path string, attempt int) error {
			if path == mountPath && attempt == 2 {
				return syscall.EIO
			}
			return nil
		})
		err := c.ensureVolumeFuseMounted(ctx, "vol-1", mountPath)
		if err == nil || !strings.Contains(err.Error(), "VOLUME_ROOT_INVALID") || !strings.Contains(err.Error(), "cannot inspect") {
			t.Fatalf("uninspectable mount point error = %v, want VOLUME_ROOT_INVALID cannot inspect", err)
		}
		assertCleanedUp(t, mountPath)
	})

	t.Run("filestore mount root swapped for a symlink", func(t *testing.T) {
		c := filestoreTestClient(t)
		installFakeMountpoint(t, 1)
		fake := installFakeFilestoreMounts(t, c)
		mountRoot := filepath.Join(base, "filestore-root")
		interceptLstat(t, func(path string, attempt int) error {
			if path != mountRoot || attempt != 2 {
				return nil
			}
			if err := os.Remove(path); err != nil {
				return err
			}
			return os.Symlink(target, path)
		})
		err := c.ensureFilestoreMounted(ctx, &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"}, mountRoot, filestoreMountPrefix+"ml-scratch")
		if err == nil || !strings.Contains(err.Error(), "VOLUME_ROOT_INVALID") || !strings.Contains(err.Error(), "symlink or not a directory") {
			t.Fatalf("swapped mount root error = %v, want VOLUME_ROOT_INVALID symlink or not a directory", err)
		}
		if fake.mounts.Load() != 0 {
			t.Fatalf("mount command ran %d times; a swapped mount root must be refused before mount", fake.mounts.Load())
		}
		assertCleanedUp(t, mountRoot)
	})

	t.Run("filestore mount root uninspectable on the re-check", func(t *testing.T) {
		c := filestoreTestClient(t)
		installFakeMountpoint(t, 1)
		fake := installFakeFilestoreMounts(t, c)
		mountRoot := filepath.Join(base, "filestore-root")
		interceptLstat(t, func(path string, attempt int) error {
			if path == mountRoot && attempt == 2 {
				return syscall.EIO
			}
			return nil
		})
		err := c.ensureFilestoreMounted(ctx, &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"}, mountRoot, filestoreMountPrefix+"ml-scratch")
		if err == nil || !strings.Contains(err.Error(), "VOLUME_ROOT_INVALID") || !strings.Contains(err.Error(), "cannot inspect") {
			t.Fatalf("uninspectable mount root error = %v, want VOLUME_ROOT_INVALID cannot inspect", err)
		}
		if fake.mounts.Load() != 0 {
			t.Fatalf("mount command ran %d times; an uninspectable mount root must be refused before mount", fake.mounts.Load())
		}
		assertCleanedUp(t, mountRoot)
	})
}

// A caller that gives up before the probe answers gets the cancellation error,
// not the timeout one: the two name different remediations.
func TestLstatBoundedReportsCancellation(t *testing.T) {
	oldLstat := lstatPath
	release := make(chan struct{})
	t.Cleanup(func() { lstatPath = oldLstat })
	lstatPath = func(string) (os.FileInfo, error) {
		<-release
		return nil, errors.New("released")
	}
	ctx, cancel := context.WithCancel(context.Background())
	cancel()

	_, err := lstatBounded(ctx, "/mnt/cancelled-cloud-path")
	close(release)
	if err == nil || !strings.Contains(err.Error(), "VOLUME_PROBE_CANCELLED") {
		t.Fatalf("lstatBounded error = %v, want VOLUME_PROBE_CANCELLED", err)
	}
}
