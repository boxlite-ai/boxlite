// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"testing"
	"testing/synctest"

	"github.com/boxlite-ai/runner/pkg/api/dto"
)

// Use an isolated PATH even for cleanup, which bypasses testProbeRunner.
func fakeVolumeCommands(t *testing.T, commands map[string]string) {
	t.Helper()
	bin := t.TempDir()
	t.Setenv("PATH", bin)
	for name, body := range commands {
		if err := os.WriteFile(filepath.Join(bin, name), []byte("#!/bin/sh\n"+body+"\n"), 0755); err != nil {
			t.Fatal(err)
		}
	}
}

func TestVolumeMountLifecycle(t *testing.T) {
	for _, tc := range []struct {
		name, command, result, wantErr string
	}{
		{"ready", "mount-s3", "ready", ""},
		{"command failed", "mount-s3", "failed", "failed to mount volume"},
		{"FUSE disappeared", "mount-s3", "gone", "mount disappeared"},
		{"NFS disappeared", "mount", "gone", "mount disappeared"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			base := t.TempDir()
			useVolumeMountBasePath(t, base)
			log := filepath.Join(base, "attempts")
			t.Setenv("ATTEMPTS", log)
			t.Setenv("RESULT", tc.result)
			fakeVolumeCommands(t, map[string]string{
				"systemd-run": `shift 2; exec "$@"`,
				"mountpoint":  `test -f "$ATTEMPTS" && test "$RESULT" = ready`,
				tc.command: `for target do :; done
printf '%s\n' "$target" >> "$ATTEMPTS"
test "$RESULT" != failed`,
			})
			c := testClient(t)
			c.volumeBackend = volumeBackendS3
			vol := dto.VolumeDTO{VolumeId: "data", MountPath: "/data"}
			root := filepath.Join(base, volumeMountPrefix+vol.VolumeId)
			if tc.command == "mount" {
				vol.Filestore = &dto.FilestoreRef{Instance: "store", Server: "server", Export: "/export"}
				root = filepath.Join(base, filestoreMountPrefix+"store")
			}
			mounts, err := c.getVolumeMounts(t.Context(), "box", []dto.VolumeDTO{vol})
			if got := commandLog(t, log); !slices.Equal(got, []string{root}) {
				t.Fatalf("mount attempts = %q, want [%s]", got, root)
			}
			if tc.wantErr != "" {
				if err == nil || !strings.Contains(err.Error(), tc.wantErr) || len(mounts) != 0 {
					t.Fatalf("got %v, %v; want no mounts and %q", mounts, err, tc.wantErr)
				}
				if _, err := os.Stat(root); !os.IsNotExist(err) {
					t.Fatalf("failed mount left its directory: %v", err)
				}
				return
			}
			if err != nil || len(mounts) != 1 || mounts[0].hostPath != root || mounts[0].mountPath != vol.MountPath {
				t.Fatalf("mounts = %+v, err = %v", mounts, err)
			}
		})
	}
}

func TestVolumeFailedMountCleanup(t *testing.T) {
	for _, tc := range []struct {
		name                    string
		existed, busy, nonempty bool
	}{
		{name: "new"},
		{name: "preexisting", existed: true},
		{name: "unmount failed", busy: true},
		{name: "local data", nonempty: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			root := t.TempDir()
			log := filepath.Join(t.TempDir(), "unmounts")
			t.Setenv("UNMOUNTS", log)
			if tc.nonempty {
				volumeTestFile(t, filepath.Join(root, "local"), "keep")
			}
			t.Setenv("VOLUME_BUSY", strconv.FormatBool(tc.busy))
			fakeVolumeCommands(t, map[string]string{
				"mountpoint": "exit 0",
				"umount":     `printf '%s\n' "$1" >> "$UNMOUNTS"; test "$VOLUME_BUSY" = false`,
			})
			ctx, cancel := context.WithCancel(t.Context())
			cancel()
			testClient(t).cleanUpFailedMount(ctx, root, tc.existed)
			if got := commandLog(t, log); !slices.Equal(got, []string{root}) {
				t.Fatalf("unmounts after cancellation = %q, want [%s]", got, root)
			}
			_, err := os.Stat(root)
			if tc.existed || tc.busy || tc.nonempty {
				if err != nil {
					t.Fatalf("expected directory to survive: %v", err)
				}
			} else if !os.IsNotExist(err) {
				t.Fatalf("expected new directory to be removed: %v", err)
			}
		})
	}
}

func TestVolumeFilestoreRefusesUnverifiedMount(t *testing.T) {
	ref := &dto.FilestoreRef{Instance: "store", Server: "server", Export: "/export"}
	for _, tc := range []struct{ name, probe, want string }{
		{"probe unavailable", "#!/dev/null\n", "cannot determine whether"},
		{"source unavailable", "#!/bin/sh\nexit 0\n", "cannot verify existing"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			base := t.TempDir()
			useVolumeMountBasePath(t, base)
			bin := t.TempDir()
			t.Setenv("PATH", bin)
			if err := os.WriteFile(filepath.Join(bin, "mountpoint"), []byte(tc.probe), 0755); err != nil {
				t.Fatal(err)
			}
			key := filestoreMountPrefix + ref.Instance
			err := testClient(t).ensureFilestoreMounted(t.Context(), ref, filepath.Join(base, key), key)
			if err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("got %v, want %s", err, tc.want)
			}
			if _, err := os.Stat(getVolumeMountRecordDir()); !os.IsNotExist(err) {
				t.Fatalf("unverified mount established ownership: %v", err)
			}
		})
	}
}

func TestVolumeMountDirectoryFailures(t *testing.T) {
	base := t.TempDir()
	useVolumeMountBasePath(t, base)
	installFakeMountpoint(t, 1)
	c := testClient(t)
	ref := &dto.FilestoreRef{Instance: "store", Server: "server", Export: "/export"}
	key := filestoreMountPrefix + ref.Instance
	// A regular file prevents both record directory creation and creation beneath it.
	blocked := getVolumeMountRecordDir()
	if err := os.WriteFile(blocked, nil, 0600); err != nil {
		t.Fatal(err)
	}
	root := filepath.Join(base, key)
	err := c.ensureFilestoreMounted(t.Context(), ref, root, key)
	if err == nil || !strings.Contains(err.Error(), "create volume mount record directory") {
		t.Fatalf("missing record directory error: %v", err)
	}
	if _, err := os.Stat(root); !os.IsNotExist(err) {
		t.Fatalf("unowned root left behind: %v", err)
	}
	// Simulate a path becoming unavailable after the initial lstat.
	interceptLstat(t, func(string, int) error { return os.ErrNotExist })
	path := filepath.Join(blocked, "root")
	if err := c.ensureVolumeFuseMounted(t.Context(), "bucket", path); err == nil || !strings.Contains(err.Error(), "create mount directory") {
		t.Fatalf("missing FUSE directory error: %v", err)
	}
	if err := c.ensureFilestoreMounted(t.Context(), ref, path, key); err == nil || !strings.Contains(err.Error(), "create filestore mount root") {
		t.Fatalf("missing NFS directory error: %v", err)
	}
}

func TestVolumeFilestorePreparationRechecksDataDirectory(t *testing.T) {
	for _, tc := range []struct{ replacement, want string }{
		{"file", "failed to create filestore data directory"},
		{"symlink", "failed to open filestore data directory"},
	} {
		t.Run(tc.replacement, func(t *testing.T) {
			base := t.TempDir()
			useVolumeMountBasePath(t, base)
			c := testClient(t)
			installFakeMountpoint(t, 1)
			installFakeFilestoreMounts(t, c)
			target := volumeTestDir(t, filepath.Join(base, "outside"))
			before, err := os.Stat(target)
			if err != nil {
				t.Fatal(err)
			}
			data := filepath.Join(base, filestoreMountPrefix+"store", "data")
			// Return the missing-path result but leave a replacement for MkdirAll.
			interceptLstat(t, func(path string, _ int) error {
				if path != data {
					return nil
				}
				var err error
				if tc.replacement == "file" {
					err = os.WriteFile(path, nil, 0600)
				} else {
					err = os.Symlink(target, path)
				}
				if err != nil {
					return err
				}
				return os.ErrNotExist
			})
			ref := &dto.FilestoreRef{Instance: "store", Server: "server", Export: "/export"}
			_, err = c.getVolumeMounts(t.Context(), "box", []dto.VolumeDTO{{VolumeId: "data", Filestore: ref}})
			if err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("unexpected preparation result: %v", err)
			}
			if after, err := os.Stat(target); err != nil || after.Mode() != before.Mode() {
				t.Fatalf("preparation changed symlink target: %v, %v", after, err)
			}
			if _, err := os.Stat(filepath.Join(getVolumeMountRecordDir(), "box.json")); !os.IsNotExist(err) {
				t.Fatalf("failed preparation published a record: %v", err)
			}
		})
	}
}

func TestVolumeFilestoreRejectsInvalidReferencesBeforeProbe(t *testing.T) {
	useVolumeMountBasePath(t, t.TempDir())
	t.Setenv("PATH", t.TempDir())
	c := testClient(t)
	c.testProbeRunner = func(context.Context, string) (bool, error) {
		t.Fatal("invalid reference reached the backend")
		return false, nil
	}
	for _, tc := range []struct{ id, instance, server, want string }{
		{"../data", "store", "server", "invalid filestore volume id"},
		{"data", "../store", "server", "invalid filestore instance"},
		{"data", "store", "", "requires both server and export"},
	} {
		ref := &dto.FilestoreRef{Instance: tc.instance, Server: tc.server, Export: "/export"}
		vol := dto.VolumeDTO{VolumeId: tc.id, Filestore: ref}
		_, err := c.filestoreVolumeMount(t.Context(), "box", vol, map[string]string{})
		if err == nil || !strings.Contains(err.Error(), tc.want) {
			t.Errorf("expected %q, got %v", tc.want, err)
		}
	}
}

func TestVolumeReadinessCancellation(t *testing.T) {
	missing := filepath.Join(t.TempDir(), "missing")
	synctest.Test(t, func(t *testing.T) {
		ctx, cancel := context.WithCancel(t.Context())
		defer cancel()
		c := testClient(t)
		probes := 0
		c.testProbeRunner = func(context.Context, string) (bool, error) {
			probes++
			if probes == 1 {
				return true, nil
			}
			cancel()
			return false, context.Canceled
		}
		err := c.waitForMountReady(ctx, missing)
		if probes != 2 || !errors.Is(err, context.Canceled) {
			t.Fatalf("expected cancellation on retry, got %d probes, %v", probes, err)
		}
	})
	ctx, cancel := context.WithCancel(t.Context())
	c := testClient(t)
	c.testProbeRunner = func(context.Context, string) (bool, error) {
		cancel()
		return true, nil
	}
	if err := c.waitForMountReady(ctx, missing); !errors.Is(err, context.Canceled) {
		t.Fatalf("expected cancellation before retry, got %v", err)
	}
}

func TestVolumeLateFailureReleasesPendingBeforeCallback(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		c := testClient(t)
		ctx, cancel := context.WithCancel(t.Context())
		cancel()
		release := make(chan struct{})
		var completed bool
		pending, err := c.runBoundedVolumeOperation(ctx, "store", func() error {
			<-release
			return errors.New("late mount failure")
		}, func() {
			completed = c.checkVolumeOperation("store") == nil
		})
		if !pending || !errors.Is(err, context.Canceled) || c.checkVolumeOperation("store") == nil {
			t.Errorf("cancelled operation not marked pending: %v, %v", pending, err)
		}
		close(release)
		synctest.Wait()
		if !completed {
			t.Fatal("late failure did not allow reclaim in completion callback")
		}
	})
}
