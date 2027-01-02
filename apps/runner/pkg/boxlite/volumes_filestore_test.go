// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"context"
	"crypto/sha256"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"testing/synctest"
	"time"

	"github.com/boxlite-ai/runner/pkg/api/dto"
	"go.opentelemetry.io/otel/codes"
	"go.opentelemetry.io/otel/trace"
)

// filestoreTestClient supplies the locks and temporary home used by lifecycle
// operations. Test cleanup owns the persistent checkpoint files.
func filestoreTestClient(t *testing.T) *Client {
	t.Helper()
	c := testClient(t)
	c.homeDir = t.TempDir()
	c.volumeMutexes = make(map[string]*sync.Mutex)
	return c
}

// useVolumeMountBasePath points every volume mount path — mount roots, data
// dirs, record files — at dir for the test. The override is a plain package
// variable rather than an env var, so restoring it is manual; tests in this
// package run sequentially, which is what makes the swap safe.
func useVolumeMountBasePath(t *testing.T, dir string) {
	t.Helper()
	volumeMountBasePathOverride = dir
	t.Cleanup(func() { volumeMountBasePathOverride = "" })
}

// installFakeMountpoint replaces the `mountpoint` binary with a script that
// appends its path argument to a log file and exits with code. The reclaim
// teardown (unmountAndRemoveDir) probes with the real exec path, not the
// testProbeRunner seam, so on a host without util-linux the only host-independent
// way to observe "the probe ran on this path" is to be the binary it runs.
// The log path is handed over through the environment because the probe
// command inherits the process environment.
func installFakeMountpoint(t *testing.T, exitCode int) string {
	t.Helper()

	binDir := t.TempDir()
	logPath := filepath.Join(t.TempDir(), "probes.log")

	script := fmt.Sprintf("#!/bin/sh\nprintf '%%s\\n' \"$1\" >> \"%s\"\nexit %d\n", logPath, exitCode)
	if err := os.WriteFile(filepath.Join(binDir, "mountpoint"), []byte(script), 0755); err != nil {
		t.Fatalf("failed to write fake mountpoint: %v", err)
	}

	t.Setenv("PATH", binDir)
	t.Setenv("FAKE_MOUNTPOINT_LOG", logPath)
	return logPath
}

func installFakeFindmnt(t *testing.T, source string) {
	t.Helper()

	binDir := t.TempDir()
	script := "#!/bin/sh\nprintf '%s\\n' \"$FAKE_FILESTORE_SOURCE\"\n"
	if err := os.WriteFile(filepath.Join(binDir, "findmnt"), []byte(script), 0755); err != nil {
		t.Fatalf("failed to write fake findmnt: %v", err)
	}
	t.Setenv("FAKE_FILESTORE_SOURCE", source)
	t.Setenv("PATH", binDir+string(os.PathListSeparator)+os.Getenv("PATH"))
}

func installFakeUmount(t *testing.T) string {
	t.Helper()

	binDir := t.TempDir()
	logPath := filepath.Join(t.TempDir(), "umounts.log")
	script := fmt.Sprintf("#!/bin/sh\nprintf '%%s\\n' \"$1\" >> \"%s\"\n", logPath)
	if err := os.WriteFile(filepath.Join(binDir, "umount"), []byte(script), 0755); err != nil {
		t.Fatalf("failed to write fake umount: %v", err)
	}
	t.Setenv("PATH", binDir+string(os.PathListSeparator)+os.Getenv("PATH"))
	return logPath
}

// commandLog reads a fake command's log as the ordered list of paths it was
// asked to operate on. A missing log means the command never ran.
func commandLog(t *testing.T, logPath string) []string {
	t.Helper()
	data, err := os.ReadFile(logPath)
	if err != nil {
		return nil
	}
	lines := strings.Split(strings.TrimSpace(string(data)), "\n")
	if len(lines) == 1 && lines[0] == "" {
		return nil
	}
	return lines
}

// The mount options are the contract with GCP Filestore discovery: the
// instance is pinned to NFSv4.1 (the only version the Zonal/Regional tiers
// serve) and hard.
// A quiet change here silently hands boxes a mount the instance cannot serve,
// so the whole argv is pinned, not the parts someone remembered.
func TestNfsMountArgsPinsTheProtocol(t *testing.T) {
	path := "/mnt/boxlite-filestore-ml"

	t.Run("defaults pin vers and hard", func(t *testing.T) {
		ref := &dto.FilestoreRef{Instance: "ml", Server: "10.0.0.7", Export: "/vol1"}
		want := []string{"-t", "nfs", "-o", "vers=4.1,hard", "10.0.0.7:/vol1", path}

		if got := nfsMountArgs(ref, path); !reflect.DeepEqual(got, want) {
			t.Errorf("nfsMountArgs mismatch\n got: %v\nwant: %v", got, want)
		}
	})

}

// An NFS mount is a kernel mount with no daemon, so there is nothing that dies
// with the runner service's cgroup — unlike the FUSE backends, the systemd-run
// scope has nothing to protect and must not be added. The hard option makes a
// mount to an unreachable server retry forever, so the 90s mount timeout is
// the only thing that can end such a mount — and it can only do so if the
// command is built with CommandContext. Asserted through Cmd.Cancel, which
// exec.CommandContext sets and exec.Command leaves nil.
func TestNfsMountCmdIsNotSystemdWrappedAndIsContextBound(t *testing.T) {
	c := testClient(t)
	ref := &dto.FilestoreRef{Instance: "ml", Server: "10.0.0.7", Export: "/vol1"}

	cmd := c.getNfsMountCmd(context.Background(), ref, "/mnt/boxlite-filestore-ml")

	if filepathBase(cmd.Args[0]) != "mount" {
		t.Errorf("nfs mount command = %q, want plain mount with no systemd-run scope", filepathBase(cmd.Args[0]))
	}
	if cmd.Cancel == nil {
		t.Error("nfs mount command is not context-bound; a hard mount to an unreachable server could not be killed")
	}
}

func TestFilestoreMountFailureCarriesBoxAndVolumeContext(t *testing.T) {
	c := filestoreTestClient(t)
	useVolumeMountBasePath(t, t.TempDir())
	c.testProbeRunner = func(context.Context, string) (bool, error) { return false, nil }
	mountErr := exec.Command("/bin/sh", "-c", "exit 32").Run()
	var wantExit *exec.ExitError
	if !errors.As(mountErr, &wantExit) {
		t.Fatalf("test mount command returned %v, want *exec.ExitError", mountErr)
	}
	c.testMountRunner = func(*exec.Cmd) error { return mountErr }

	_, err := c.getVolumeMounts(context.Background(), "box1", []dto.VolumeDTO{{
		VolumeId:  "vol1",
		MountPath: "/data",
		Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"},
	}})
	if err == nil {
		t.Fatal("expected the mount failure")
	}
	for _, want := range []string{"FILESTORE_VOLUME_PREPARE_FAILED", "box1", "vol1", "ml-scratch", "exit status 32"} {
		if !strings.Contains(err.Error(), want) {
			t.Errorf("mount error %q does not contain %q", err, want)
		}
	}
	var gotExit *exec.ExitError
	if !errors.As(err, &gotExit) || gotExit.ExitCode() != 32 {
		t.Errorf("mount error %v does not preserve exit code 32", err)
	}
}

// The volume id is what makes stop/start keep the data — and what makes
// sharing possible: the same volume derives the same directory whatever box
// mounts it, and a destroyed box's data stays reachable under the volume id.
func TestFilestoreDataDirDerivation(t *testing.T) {
	root := "/mnt/boxlite-filestore-ml"

	if got, want := filestoreDataDir(root, "vol1"), filepath.Join(root, "vol1"); got != want {
		t.Errorf("filestoreDataDir(root, vol1) = %q, want %q", got, want)
	}
	if got, want := filestoreDataDir(root, "vol2"), filepath.Join(root, "vol2"); got != want {
		t.Errorf("filestoreDataDir(root, vol2) = %q, want %q", got, want)
	}
}

// The record is what the orphan reclaimer keys off, so a missing backend label,
// a missing dataDir or a torn file would all silently change what cleanup
// decides is ours to delete. The literal written shape is asserted through a
// neutral struct — both entries and the legacy paths field — because the
// record's own compat UnmarshalJSON folds paths into entries and would blur
// the write into a different shape than the file carries.
func TestRecordBoxVolumeMountsWritesEntries(t *testing.T) {
	ctx := context.Background()
	base := t.TempDir()
	useVolumeMountBasePath(t, base)

	s3Root := filepath.Join(base, "boxlite-volume-abc")
	fsRoot := filepath.Join(base, "boxlite-filestore-ml")
	dataDir := filestoreDataDir(fsRoot, "vol1")

	c := filestoreTestClient(t)
	err := c.recordBoxVolumeMounts(ctx, "box1", []volumeMount{
		{hostPath: s3Root, mountPath: "/data", rootPath: s3Root, backend: volumeBackendS3},
		{hostPath: dataDir, mountPath: "/nfs", rootPath: fsRoot, backend: volumeBackendFilestore, dataDir: dataDir, filestoreInstance: "ml"},
	})
	if err != nil {
		t.Fatalf("recordBoxVolumeMounts failed: %v", err)
	}

	data, err := os.ReadFile(filepath.Join(getVolumeMountRecordDir(), "box1.json"))
	if err != nil {
		t.Fatalf("record file missing: %v", err)
	}
	var written struct {
		BoxID   string                `json:"boxId"`
		Entries []boxVolumeMountEntry `json:"entries"`
		Paths   []string              `json:"paths"`
	}
	if err := json.Unmarshal(data, &written); err != nil {
		t.Fatalf("record does not parse: %v", err)
	}

	if written.BoxID != "box1" {
		t.Errorf("record boxId = %q, want box1", written.BoxID)
	}
	want := []boxVolumeMountEntry{
		{Backend: volumeBackendS3, RootPath: s3Root},
		{Backend: volumeBackendFilestore, RootPath: fsRoot, FilestoreInstance: "ml", DataDir: dataDir},
	}
	if len(written.Entries) != len(want) {
		t.Fatalf("record has %d entries\n got: %#v\nwant: %#v", len(written.Entries), written.Entries, want)
	}
	for i := range want {
		if !reflect.DeepEqual(written.Entries[i], want[i]) {
			t.Errorf("entry %d mismatch\n got: %#v\nwant: %#v", i, written.Entries[i], want[i])
		}
	}

	// paths (legacy) is written alongside entries for one release cycle: a
	// runner binary rolled back to the pre-entries version reads only paths,
	// and an entries-only record would read as zero references — its cleanup
	// would then reclaim live mounts. Same rootPath set as the entries carry.
	if wantPaths := []string{s3Root, fsRoot}; !reflect.DeepEqual(written.Paths, wantPaths) {
		t.Errorf("record paths = %v, want %v (the legacy double-write)", written.Paths, wantPaths)
	}

	// Read back through the production reader: the fold turns paths into extra
	// entries alongside the real ones, so the reader sees four entries — but
	// the in-use map keys dedup the overlap, and each rootPath counts exactly
	// once. A fold that double-counted would surface here as len(inUse) > 2.
	inUse, err := c.getRecordedVolumeMounts()
	if err != nil {
		t.Fatalf("getRecordedVolumeMounts failed: %v", err)
	}
	if len(inUse) != 2 || !inUse[s3Root] || !inUse[fsRoot] {
		t.Errorf("in-use mounts = %v, want exactly %q and %q once each", inUse, s3Root, fsRoot)
	}

	// The write is temp file plus rename so a reader mid-file never sees a torn
	// half; the temp name does not end in .json precisely so the record scanner
	// skips it. A leftover .tmp means the rename path was skipped or broken.
	leftovers, err := filepath.Glob(filepath.Join(getVolumeMountRecordDir(), "*.tmp"))
	if err != nil {
		t.Fatalf("glob failed: %v", err)
	}
	if len(leftovers) != 0 {
		t.Errorf("record write left temp files behind: %v", leftovers)
	}
}

// A record written before filestore existed carries bare paths and no backend.
// Every reader must see those as object-storage entries — filestore did not
// exist then, and the reclaimer counts the path regardless — so the legacy
// shape folds, the path stays in use, and nothing the old records referenced
// can be reclaimed.
func TestLegacyRecordReadsAsObjectStorageEntries(t *testing.T) {
	base := t.TempDir()
	useVolumeMountBasePath(t, base)

	recordDir := getVolumeMountRecordDir()
	if err := os.MkdirAll(recordDir, 0755); err != nil {
		t.Fatalf("mkdir record dir: %v", err)
	}
	legacyPath := filepath.Join(base, "boxlite-volume-abc")
	legacy := fmt.Sprintf(`{"boxId":"box-legacy","paths":["%s"]}`, legacyPath)
	if err := os.WriteFile(filepath.Join(recordDir, "box-legacy.json"), []byte(legacy), 0644); err != nil {
		t.Fatalf("write legacy record: %v", err)
	}

	// The fold itself: reading the record through the compat path must label
	// the bare path as an object-storage mount.
	var record boxVolumeMountRecord
	data, err := os.ReadFile(filepath.Join(recordDir, "box-legacy.json"))
	if err != nil {
		t.Fatalf("read legacy record: %v", err)
	}
	if err := json.Unmarshal(data, &record); err != nil {
		t.Fatalf("legacy record does not parse: %v", err)
	}
	if len(record.Entries) != 1 || record.Entries[0].Backend != volumeBackendS3 || record.Entries[0].RootPath != legacyPath {
		t.Errorf("legacy record folded to %#v, want one s3 entry for %q", record.Entries, legacyPath)
	}

	c := filestoreTestClient(t)
	inUse, err := c.getRecordedVolumeMounts()
	if err != nil {
		t.Fatalf("getRecordedVolumeMounts failed: %v", err)
	}
	if !inUse[legacyPath] {
		t.Errorf("the legacy path %q is not counted as in use: %v", legacyPath, inUse)
	}
}

// fakeFilestoreMounts installs the two test seams over the NFS mount path so a
// test can drive it without a real mount. The probe answers from the same map
// the fake mount command fills, which is what makes the readiness wait pass:
// the moment a root is "mounted", every later probe sees it — including the
// next goroutine's is-mounted check. Counting real mounts would need a real
// NFS server; counting through these seams needs none.
type fakeFilestoreMounts struct {
	mounts atomic.Int64
	probes atomic.Int64

	mu      sync.Mutex
	mounted map[string]bool
}

func installFakeFilestoreMounts(t *testing.T, c *Client) *fakeFilestoreMounts {
	t.Helper()
	installFakeFindmnt(t, "10.0.0.7:/vol1")
	f := &fakeFilestoreMounts{mounted: make(map[string]bool)}
	c.testMountRunner = func(cmd *exec.Cmd) error {
		f.mounts.Add(1)
		f.mu.Lock()
		defer f.mu.Unlock()
		f.mounted[cmd.Args[len(cmd.Args)-1]] = true
		return nil
	}
	c.testProbeRunner = func(_ context.Context, path string) (bool, error) {
		f.probes.Add(1)
		f.mu.Lock()
		defer f.mu.Unlock()
		return f.mounted[path], nil
	}
	return f
}

// Concurrent preparation of filestore volumes on one instance must run the
// mount command exactly once. The per-instance mutex is taken by
// filestoreVolumeMount (ensureFilestoreMounted no longer locks on its own) and
// held across ensure-mount, data directory and record write, so the goroutines
// serialize and whoever wins mounts and becomes ready before releasing the
// lock — everyone else's probe answers "mounted" and skips. This is the
// design's decidable assertion: a mount command per goroutine (10), or a probe
// that cannot mark the map (so every goroutine mounts), both fail here.
func TestConcurrentGetVolumeMountsRunsFilestoreMountOnce(t *testing.T) {
	ctx := context.Background()
	useVolumeMountBasePath(t, t.TempDir())

	c := filestoreTestClient(t)
	fake := installFakeFilestoreMounts(t, c)

	volumes := []dto.VolumeDTO{{VolumeId: "vol-concurrent", MountPath: "/data", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"}}}

	const goroutines = 10
	errs := make([]error, goroutines)
	var wg sync.WaitGroup
	for i := 0; i < goroutines; i++ {
		wg.Add(1)
		go func(i int) {
			defer wg.Done()
			_, err := c.getVolumeMounts(ctx, "box1", append([]dto.VolumeDTO(nil), volumes...))
			errs[i] = err
		}(i)
	}
	wg.Wait()

	for i, err := range errs {
		if err != nil {
			t.Errorf("goroutine %d: getVolumeMounts failed: %v", i, err)
		}
	}
	if got := fake.mounts.Load(); got != 1 {
		t.Errorf("mount command ran %d times, want exactly once", got)
	}
	if got := fake.probes.Load(); got == 0 {
		t.Error("no probe ever ran, so the skip-after-mount path was never exercised")
	}
}

// getVolumeMounts is the whole filestore preparation for a box's volume list:
// under one instance mutex it mounts the instance once (however many volumes
// reference it), derives each volume's data directory from the declaration
// order, and leaves both the directories and the referencing record behind.
// Every observable here is something a box's first bind mount depends on.
func TestGetVolumeMountsPreparesFilestoreVolumes(t *testing.T) {
	ctx := context.Background()
	base := t.TempDir()
	useVolumeMountBasePath(t, base)

	root := filepath.Join(base, filestoreMountPrefix+"ml-scratch")

	c := filestoreTestClient(t)
	fake := installFakeFilestoreMounts(t, c)

	mounts, err := c.getVolumeMounts(ctx, "box1", []dto.VolumeDTO{
		{VolumeId: "vol-a", MountPath: "/a", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"}},
		{VolumeId: "vol-b", MountPath: "/b", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"}},
	})
	if err != nil {
		t.Fatalf("getVolumeMounts failed: %v", err)
	}
	if c.homeDir == "" {
		t.Fatal("filestore test client requires a temporary home")
	}
	if id, err := c.nativeBoxID("box1"); err != nil || id != "box1" {
		t.Fatalf("nativeBoxID without a journal = %q, %v; want box1", id, err)
	}

	// Two declared volumes on one instance: two distinct data directories,
	// each named by its volume id, behind one shared mount root, both labeled
	// filestore with the instance that backs them.
	want := []volumeMount{
		{
			hostPath:          filestoreDataDir(root, "vol-a"),
			mountPath:         "/a",
			rootPath:          root,
			backend:           volumeBackendFilestore,
			dataDir:           filestoreDataDir(root, "vol-a"),
			filestoreInstance: "ml-scratch",
		},
		{
			hostPath:          filestoreDataDir(root, "vol-b"),
			mountPath:         "/b",
			rootPath:          root,
			backend:           volumeBackendFilestore,
			dataDir:           filestoreDataDir(root, "vol-b"),
			filestoreInstance: "ml-scratch",
		},
	}
	if len(mounts) != len(want) {
		t.Fatalf("getVolumeMounts returned %d mounts\n got: %#v\nwant: %#v", len(mounts), mounts, want)
	}
	for i := range want {
		if !reflect.DeepEqual(mounts[i], want[i]) {
			t.Errorf("mount %d mismatch\n got: %#v\nwant: %#v", i, mounts[i], want[i])
		}
	}

	// The data directories must exist on disk and be world-writable: NFS
	// permissions are real, so the chmod after mkdir is load-bearing, not
	// decoration.
	for _, m := range mounts {
		info, err := os.Stat(m.hostPath)
		if err != nil {
			t.Fatalf("data directory %s missing: %v", m.hostPath, err)
		}
		if got := info.Mode().Perm(); got != 0777 {
			t.Errorf("data directory %s has mode %o, want 0777", m.hostPath, got)
		}
	}

	// Both volumes share the instance's mount root, so the mount command runs
	// once for the pair.
	if got := fake.mounts.Load(); got != 1 {
		t.Errorf("mount command ran %d times, want exactly once for two volumes on one instance", got)
	}

	// The referencing record must already carry both entries — and the legacy
	// paths field must carry both volumes' rootPath alongside them, or a
	// rolled-back runner binary would read the box as referencing nothing and
	// reclaim a live mount. Read through a neutral struct: the record's own
	// UnmarshalJSON folds paths into entries and would blur the count.
	data, err := os.ReadFile(filepath.Join(getVolumeMountRecordDir(), "box1.json"))
	if err != nil {
		t.Fatalf("box volume mount record missing: %v", err)
	}
	var written struct {
		Entries []boxVolumeMountEntry `json:"entries"`
		Paths   []string              `json:"paths"`
	}
	if err := json.Unmarshal(data, &written); err != nil {
		t.Fatalf("record does not parse: %v", err)
	}
	if len(written.Entries) != 2 {
		t.Errorf("record has %d entries, want 2 (one per declared volume): %#v", len(written.Entries), written.Entries)
	}
	for _, m := range mounts {
		found := false
		for _, p := range written.Paths {
			if p == m.rootPath {
				found = true
				break
			}
		}
		if !found {
			t.Errorf("record paths %v does not contain the rootPath %s of volume %s (legacy double-write missing)", written.Paths, m.rootPath, m.mountPath)
		}
	}
}

// The volume id names the data directory — the bucket-alignment contract:
// two boxes mounting the same volume land in the same directory and share
// data, a destroyed box's directory stays reachable by mounting the volume
// into a new box, and one box declaring the same volume at two guest paths
// binds the same directory twice.
func TestFilestoreVolumesShareTheDirectoryByVolumeId(t *testing.T) {
	ctx := context.Background()
	base := t.TempDir()
	useVolumeMountBasePath(t, base)

	c := filestoreTestClient(t)
	installFakeFilestoreMounts(t, c)

	box1, err := c.getVolumeMounts(ctx, "box1", []dto.VolumeDTO{
		{VolumeId: "vol-shared", MountPath: "/data", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"}},
	})
	if err != nil {
		t.Fatalf("box1 getVolumeMounts failed: %v", err)
	}

	// A second box mounting the same volume derives the same data directory:
	// what makes cross-box sharing (and post-destroy remount) real.
	box2, err := c.getVolumeMounts(ctx, "box2", []dto.VolumeDTO{
		{VolumeId: "vol-shared", MountPath: "/data", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"}},
	})
	if err != nil {
		t.Fatalf("box2 getVolumeMounts failed: %v", err)
	}
	if box1[0].hostPath != box2[0].hostPath {
		t.Fatalf("boxes sharing a volume derived different data directories: %q vs %q", box1[0].hostPath, box2[0].hostPath)
	}

	// One box declaring the same volume twice binds the same directory at
	// both guest paths.
	oneBox, err := c.getVolumeMounts(ctx, "box3", []dto.VolumeDTO{
		{VolumeId: "vol-shared", MountPath: "/x", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"}},
		{VolumeId: "vol-shared", MountPath: "/y", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"}},
	})
	if err != nil {
		t.Fatalf("box3 getVolumeMounts failed: %v", err)
	}
	if oneBox[0].hostPath != oneBox[1].hostPath {
		t.Fatalf("one box declaring a volume twice derived different data directories: %q vs %q", oneBox[0].hostPath, oneBox[1].hostPath)
	}
}

// Design §4.5.2 ordering, pinned end to end: the referencing record is written
// inside filestoreVolumeMount's critical section, so the moment getVolumeMounts
// returns the reference is already visible — there is no window in which a
// reclaim's in-lock rescan could miss it. If the record write ever moved out
// of the lock, the reclaim here would proceed past the rescan to the probe
// (and then the umount), the probe counter would move, and this test would
// fail.
func TestRecordWriteHappensUnderTheInstanceLock(t *testing.T) {
	ctx := context.Background()
	base := t.TempDir()
	useVolumeMountBasePath(t, base)
	probeLogPath := installFakeMountpoint(t, 0)
	root := filepath.Join(base, filestoreMountPrefix+"ml-scratch")
	c := filestoreTestClient(t)
	installFakeFilestoreMounts(t, c)

	recordStarted := make(chan struct{})
	allowRecord := make(chan struct{})
	var seam func(context.Context, string, boxVolumeMountRecord) error
	seam = func(ctx context.Context, boxID string, record boxVolumeMountRecord) error {
		close(recordStarted)
		<-allowRecord
		c.writeRecordSeam = nil
		err := c.writeBoxVolumeMountRecord(ctx, boxID, record)
		c.writeRecordSeam = seam
		return err
	}
	c.writeRecordSeam = seam

	createDone := make(chan error, 1)
	go func() {
		_, err := c.getVolumeMounts(ctx, "box1", []dto.VolumeDTO{
			{VolumeId: "vol1", MountPath: "/data", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"}},
		})
		createDone <- err
	}()
	<-recordStarted

	reclaimDone := make(chan struct{})
	go func() {
		c.reclaimFilestoreMount(ctx, root)
		close(reclaimDone)
	}()
	select {
	case <-reclaimDone:
		t.Error("reclaim completed while the record writer held the instance lock")
	case <-time.After(100 * time.Millisecond):
	}
	if got := commandLog(t, probeLogPath); got != nil {
		t.Errorf("reclaim probed %v before the record write completed", got)
	}

	close(allowRecord)
	if err := <-createDone; err != nil {
		t.Fatalf("getVolumeMounts failed: %v", err)
	}
	<-reclaimDone
	if got := commandLog(t, probeLogPath); got != nil {
		t.Errorf("reclaim probed %v after the record became visible", got)
	}
}

// The outer cleanup scan is stale the moment it finishes: between it and the
// unmount, a Create can mount the instance and write a reference record. The
// in-lock rescan is what closes that window — it must see the reference and
// skip before any probe or umount happens. The probe here is the real exec
// path with a fake `mountpoint` binary: if the rescan were ever removed,
// reclaim would reach the probe (and try to unmount a live mount), the log
// would gain an entry, and this test would fail. With the rescan intact the
// probe is never reached.
func TestReclaimRescansRecordsUnderTheInstanceLock(t *testing.T) {
	ctx := context.Background()
	base := t.TempDir()
	useVolumeMountBasePath(t, base)
	probeLogPath := installFakeMountpoint(t, 0 /* claim mounted */)

	root := filepath.Join(base, "boxlite-filestore-ml")
	if err := os.MkdirAll(root, 0755); err != nil {
		t.Fatalf("mkdir mount root: %v", err)
	}

	// Simulate a create that landed between the outer scan and the reclaim:
	// nothing referenced the root when cleanup decided "orphaned", and by the
	// time the reclaim takes the lock, the record exists.
	c := filestoreTestClient(t)
	if err := c.recordBoxVolumeMounts(ctx, "box-late", []volumeMount{
		{hostPath: filestoreDataDir(root, "vol-late"), mountPath: "/nfs", rootPath: root, backend: volumeBackendFilestore, filestoreInstance: "ml"},
	}); err != nil {
		t.Fatalf("recordBoxVolumeMounts failed: %v", err)
	}

	c.reclaimFilestoreMount(ctx, root)

	if got := commandLog(t, probeLogPath); got != nil {
		t.Errorf("reclaim probed %v; the in-lock rescan must see the reference and skip before any probe or umount", got)
	}
}

// The cleanup scan must cover both mount families and act only on what the
// records prove.
//
// a. A filestore root a record still references survives — and to prove the
//
//	loop actually ran and decided rather than aborting early, an orphaned
//	object-storage directory planted next to it is reclaimed in the same run.
//	The filestore root is never probed; the orphan is.
//
// b. A filestore root no record references is reclaimed: the probe (fake,
//
//	answering "not a mountpoint") reports not mounted, the directory is
//	empty, and it is removed. The probe log naming the root is what makes
//	the removal decidable — it shows the reclaim path was reached, rather
//	than the run passing because the directory survived for some other
//	reason.
func TestCleanupOrphanedVolumeMountsEndToEnd(t *testing.T) {
	ctx := context.Background()

	t.Run("a referenced filestore mount survives", func(t *testing.T) {
		base := t.TempDir()
		useVolumeMountBasePath(t, base)
		probeLogPath := installFakeMountpoint(t, 1 /* not mounted */)

		root := filepath.Join(base, "boxlite-filestore-ml")
		if err := os.MkdirAll(root, 0755); err != nil {
			t.Fatalf("mkdir mount root: %v", err)
		}

		c := filestoreTestClient(t)
		if err := c.recordBoxVolumeMounts(ctx, "box-a", []volumeMount{
			{hostPath: filestoreDataDir(root, "vol-a"), mountPath: "/nfs", rootPath: root, backend: volumeBackendFilestore, filestoreInstance: "ml"},
		}); err != nil {
			t.Fatalf("recordBoxVolumeMounts failed: %v", err)
		}

		// An unreferenced object-storage directory: if cleanup never entered
		// its loop (a glob or records error aborts silently), this control
		// would survive and the survival of the filestore root would mean
		// nothing. Its removal proves the run decided.
		orphan := filepath.Join(base, "boxlite-volume-orphan")
		if err := os.MkdirAll(orphan, 0755); err != nil {
			t.Fatalf("mkdir orphan: %v", err)
		}

		c.CleanupOrphanedVolumeMounts(ctx)

		if _, err := os.Stat(root); err != nil {
			t.Errorf("the referenced filestore root %s did not survive cleanup: %v", root, err)
		}
		if _, err := os.Stat(orphan); !os.IsNotExist(err) {
			t.Errorf("the orphaned object-storage directory %s was not reclaimed (stat err: %v)", orphan, err)
		}
		if got, want := commandLog(t, probeLogPath), []string{orphan}; !reflect.DeepEqual(got, want) {
			t.Errorf("probe log = %v, want exactly [%s]; the referenced root must not be probed at all", got, orphan)
		}
	})

	t.Run("an orphaned filestore mount is reclaimed", func(t *testing.T) {
		base := t.TempDir()
		useVolumeMountBasePath(t, base)
		probeLogPath := installFakeMountpoint(t, 1 /* not mounted */)

		// getRecordedVolumeMounts refuses to act without the records dir, and
		// cleanup honors that refusal — the dir must exist even when empty.
		if err := os.MkdirAll(getVolumeMountRecordDir(), 0755); err != nil {
			t.Fatalf("mkdir record dir: %v", err)
		}
		root := filepath.Join(base, "boxlite-filestore-ml")
		if err := os.MkdirAll(root, 0755); err != nil {
			t.Fatalf("mkdir mount root: %v", err)
		}

		c := filestoreTestClient(t)
		c.CleanupOrphanedVolumeMounts(ctx)

		if _, err := os.Stat(root); !os.IsNotExist(err) {
			t.Errorf("the orphaned filestore root %s was not reclaimed (stat err: %v)", root, err)
		}
		if got, want := commandLog(t, probeLogPath), []string{root}; !reflect.DeepEqual(got, want) {
			t.Errorf("probe log = %v, want exactly [%s]; the reclaim must have reached the probe on the root", got, root)
		}
	})
}

// The volume id names the data directory under the instance's mount root, so
// the id is path material from the dispatching API's hands. A
// traversal-shaped id would escape the mount root entirely; an empty one
// would name the mount root itself, putting every volume of the instance
// behind one box's bind mount. The control plane mints uuids, but this
// boundary must not lean on that — same posture as the box id guard.
func TestCleanupReclaimsRecentOrphanedFilestoreMount(t *testing.T) {
	useVolumeMountBasePath(t, t.TempDir())
	root := filepath.Join(getVolumeMountBasePath(), filestoreMountPrefix+"ml-scratch")
	if err := os.MkdirAll(root, 0755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(getVolumeMountRecordDir(), 0755); err != nil {
		t.Fatal(err)
	}
	c := filestoreTestClient(t)
	c.volumeCleanup = volumeCleanupConfig{exclusionPeriod: time.Hour}
	c.testProbeRunner = func(context.Context, string) (bool, error) { return true, nil }
	umountLogPath := installFakeUmount(t)

	c.CleanupOrphanedVolumeMounts(context.Background())

	if got, want := commandLog(t, umountLogPath), []string{root}; !reflect.DeepEqual(got, want) {
		t.Fatalf("umount log = %v, want %v; instance-lock reclaim must guard the recent mount instead of stating the NFS root", got, want)
	}
}

func TestFilestoreVolumeIdIsPathGuarded(t *testing.T) {
	ctx := context.Background()
	base := t.TempDir()
	useVolumeMountBasePath(t, base)

	c := filestoreTestClient(t)
	fake := installFakeFilestoreMounts(t, c)

	for _, id := range []string{"", ".", "../escape", "a/b", "a\\b", ".."} {
		_, err := c.getVolumeMounts(ctx, "box1", []dto.VolumeDTO{
			{VolumeId: id, MountPath: "/data", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"}},
		})
		if err == nil {
			t.Fatalf("volume id %q: expected the path guard to refuse it, got nil", id)
		}
		if !strings.Contains(err.Error(), "invalid volume id") {
			t.Fatalf("volume id %q: expected the volume shape guard error, got %q", id, err)
		}
	}

	// The refusal must precede all mount and directory work: nothing ran.
	if fake.mounts.Load() != 0 {
		t.Errorf("mount command ran %d times; the guard must refuse before any mount work", fake.mounts.Load())
	}
}

func TestFilestoreInstanceIsPathGuarded(t *testing.T) {
	ctx := context.Background()
	base := t.TempDir()
	useVolumeMountBasePath(t, base)

	c := filestoreTestClient(t)
	fake := installFakeFilestoreMounts(t, c)

	for _, instance := range []string{"", "../escape", "a/b", "a\\b", "ML", "-ml", strings.Repeat("a", 64)} {
		_, err := c.getVolumeMounts(ctx, "box1", []dto.VolumeDTO{
			{VolumeId: "vol-1", MountPath: "/data", Filestore: &dto.FilestoreRef{Instance: instance, Server: "10.0.0.7", Export: "/vol1"}},
		})
		if err == nil {
			t.Fatalf("instance %q: expected the path guard to refuse it, got nil", instance)
		}
		if !strings.Contains(err.Error(), "invalid filestore instance") {
			t.Fatalf("instance %q: expected the instance guard error, got %q", instance, err)
		}
	}

	if fake.mounts.Load() != 0 {
		t.Errorf("mount command ran %d times; the guard must refuse before any mount work", fake.mounts.Load())
	}
}

func TestFilestoreVolumePlansSubpathWithoutCreatingIt(t *testing.T) {
	ctx := context.Background()
	base := t.TempDir()
	useVolumeMountBasePath(t, base)

	c := filestoreTestClient(t)
	fake := installFakeFilestoreMounts(t, c)
	subpath := "nested"
	readonly := false

	mount, err := c.getVolumeMounts(ctx, "box1", []dto.VolumeDTO{
		{VolumeId: "vol-1", MountPath: "/data", Subpath: &subpath, ReadOnly: readonly, Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"}},
	})
	if err != nil {
		t.Fatalf("getVolumeMounts failed: %v", err)
	}
	if mount[0].hostPath != filestoreDataDir(filepath.Join(base, filestoreMountPrefix+"ml-scratch"), "vol-1") {
		t.Fatalf("hostPath = %q, want the Filestore volume root", mount[0].hostPath)
	}
	if mount[0].subPath != subpath || mount[0].readOnly != readonly {
		t.Fatalf("mount = %#v, want subPath=%q readOnly=%t", mount[0], subpath, readonly)
	}
	if _, err := os.Lstat(filepath.Join(mount[0].hostPath, subpath)); !os.IsNotExist(err) {
		t.Fatalf("Runner created subpath before guest resolution (stat err: %v)", err)
	}
	if fake.mounts.Load() != 1 {
		t.Errorf("mount command ran %d times; a valid Filestore volume must mount its NFS root once", fake.mounts.Load())
	}
}

func TestCreateReclaimsNewMountWhenPreparationFailsBeforeFirstRecord(t *testing.T) {
	recorder := spanRecorder(t)
	var homeDir string
	t.Cleanup(func() {
		if homeDir != "" {
			if _, err := os.Stat(homeDir); !errors.Is(err, os.ErrNotExist) {
				t.Errorf("test home survived cleanup: %v", err)
			}
		}
	})
	workDir := t.TempDir()
	t.Chdir(workDir)
	ctx := context.Background()
	base := t.TempDir()
	useVolumeMountBasePath(t, base)
	c := filestoreTestClient(t)
	homeDir = c.homeDir
	fake := installFakeFilestoreMounts(t, c)
	umountLogPath := installFakeUmount(t)
	c.prepareRunner = func(string) error { return errors.New("injected prepare failure") }
	root := filepath.Join(base, filestoreMountPrefix+"ml-scratch")
	recordDir := getVolumeMountRecordDir()
	if _, err := os.Stat(recordDir); !os.IsNotExist(err) {
		t.Fatalf("record directory existed before the first mount: %v", err)
	}

	outbound := true
	_, _, err := c.Create(ctx, dto.CreateBoxDTO{
		Id: "abc123def456", OutboundEnabled: &outbound,
		Volumes: []dto.VolumeDTO{{
			VolumeId: "vol-ok", MountPath: "/data", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"},
		}},
	})
	if err == nil || !strings.Contains(err.Error(), "injected prepare failure") {
		t.Fatalf("Create returned %v, want prepare failure", err)
	}
	if got := fake.mounts.Load(); got != 1 {
		t.Fatalf("mount command ran %d times, want one ready mount before preparation", got)
	}
	mount := findRecordedSpan(recorder, "box.volume_mount")
	prepare := findRecordedSpan(recorder, "box.create_prepare")
	if mount == nil || prepare == nil || mount.Parent().SpanID() != prepare.SpanContext().SpanID() {
		t.Fatal("missing volume mount under create preparation")
	}
	requireSpanExcludes(t, mount, "10.0.0.7")
	if got, want := commandLog(t, umountLogPath), []string{root}; !reflect.DeepEqual(got, want) {
		t.Errorf("umount log = %v, want %v; preparation failed before the first record and stranded the new mount", got, want)
	}
	if _, statErr := os.Stat(root); !os.IsNotExist(statErr) {
		t.Errorf("new filestore root survived preparation failure: %v", statErr)
	}
	if _, err := os.Stat(filepath.Join(workDir, "work", "checkpoint-operations")); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("checkpoint storage escaped test home: %v", err)
	}
	lockPath := filepath.Join(c.homeDir, "work", "checkpoint-operations", fmt.Sprintf("%x.lock", sha256.Sum256([]byte("abc123def456"))))
	if _, err := os.Stat(lockPath); err != nil {
		t.Fatalf("checkpoint lock missing from test home: %v", err)
	}
}

// A create that fails partway through its volume list must remove the partial
// record and reclaim the NFS mount when no box references it. A reference from
// another box must keep the mount intact through the same rollback.
func TestCreateRollsBackTheRecordWhenALaterVolumeFails(t *testing.T) {
	ctx := context.Background()
	base := t.TempDir()
	useVolumeMountBasePath(t, base)

	c := filestoreTestClient(t)
	installFakeFilestoreMounts(t, c)
	umountLogPath := installFakeUmount(t)
	root := filepath.Join(base, filestoreMountPrefix+"ml-scratch")
	boxID := "abc123def456"
	outbound := true
	volumes := []dto.VolumeDTO{
		{VolumeId: "vol-ok", MountPath: "/a", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"}},
		{VolumeId: "vol-clash", MountPath: "/b", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.8", Export: "/vol2"}},
	}

	_, _, err := c.Create(ctx, dto.CreateBoxDTO{
		Id:              boxID,
		OutboundEnabled: &outbound,
		Volumes:         volumes,
	})
	if err == nil {
		t.Fatal("expected the conflicting-target failure from the second volume, got nil")
	}
	if !strings.Contains(err.Error(), "conflicting filestore target") {
		t.Fatalf("expected the conflicting-target error, got %q", err)
	}

	recordPath := filepath.Join(getVolumeMountRecordDir(), boxID+".json")
	if _, statErr := os.Stat(recordPath); !os.IsNotExist(statErr) {
		t.Fatalf("volume mount record survived the failed create: %v", statErr)
	}
	if got, want := commandLog(t, umountLogPath), []string{root}; !reflect.DeepEqual(got, want) {
		t.Errorf("umount log = %v, want %v; the failed create left its unreferenced mount behind", got, want)
	}
	if _, statErr := os.Stat(root); !os.IsNotExist(statErr) {
		t.Errorf("unreferenced filestore root survived the failed create: %v", statErr)
	}

	c = filestoreTestClient(t)
	installFakeFilestoreMounts(t, c)
	umountLogPath = installFakeUmount(t)
	if _, err := c.getVolumeMounts(ctx, "box-other", volumes[:1]); err != nil {
		t.Fatalf("failed to establish another box's mount reference: %v", err)
	}

	_, _, err = c.Create(ctx, dto.CreateBoxDTO{
		Id:              boxID,
		OutboundEnabled: &outbound,
		Volumes:         volumes,
	})
	if err == nil || !strings.Contains(err.Error(), "conflicting filestore target") {
		t.Fatalf("Create with an existing reference returned %v, want conflicting-target failure", err)
	}
	if got := commandLog(t, umountLogPath); got != nil {
		t.Errorf("rollback unmounted %v despite another box's reference", got)
	}
	if _, statErr := os.Stat(root); statErr != nil {
		t.Errorf("filestore root referenced by another box was removed: %v", statErr)
	}
	if _, readErr := c.readBoxVolumeMountRecord("box-other"); readErr != nil {
		t.Errorf("another box's reference did not survive rollback: %v", readErr)
	}
}

// A Start's metadata replay re-prepares the box's volumes while the box's
// record from its create is already on disk. The filestore volume writes its
// entry inside the instance critical section BEFORE the rest of the volume
// list is processed; when a later volume fails there (here: the object-storage
// volume's FUSE ensure), the error propagates and the replay never reaches the
// full record rewrite that ends a successful one. The in-lock write must MERGE
// into the existing record, never replace it: a replacement publishes only the
// processed prefix, the truncated record stops counting the s3 volume's
// reference, and the orphan reclaimer would reclaim a live mount of a box that
// is still running.
func TestStartReplayFailureKeepsExistingRecordEntries(t *testing.T) {
	ctx := context.Background()
	base := t.TempDir()
	useVolumeMountBasePath(t, base)

	c := filestoreTestClient(t)
	installFakeFilestoreMounts(t, c)
	// The filestore root probes mounted (its work is done); the object-storage
	// mount root's probe is the injected failure, so getVolumeMounts dies on
	// the second volume of the list.
	c.testProbeRunner = func(_ context.Context, path string) (bool, error) {
		if strings.Contains(path, volumeMountPrefix) {
			return false, fmt.Errorf("injected fuse ensure failure")
		}
		return true, nil
	}

	fsRoot := filepath.Join(base, filestoreMountPrefix+"ml-scratch")
	s3Root := filepath.Join(base, volumeMountPrefix+"vol-x")
	dataDir := filestoreDataDir(fsRoot, "vol-ok")

	// The box was created earlier and its full record is on disk: one
	// filestore volume, one object-storage volume.
	if err := c.recordBoxVolumeMounts(ctx, "abc123def456", []volumeMount{
		{hostPath: dataDir, mountPath: "/a", rootPath: fsRoot, backend: volumeBackendFilestore, dataDir: dataDir, filestoreInstance: "ml-scratch"},
		{hostPath: s3Root, mountPath: "/b", rootPath: s3Root, backend: volumeBackendS3},
	}); err != nil {
		t.Fatalf("recordBoxVolumeMounts failed: %v", err)
	}

	metadata := map[string]string{
		"volumes": `[{"volumeId":"vol-ok","mountPath":"/a","filestore":{"instance":"ml-scratch","server":"10.0.0.7","export":"/vol1"}},{"volumeId":"vol-x","mountPath":"/b"}]`,
	}
	err := c.ensureVolumeMountsFromMetadata(ctx, "abc123def456", metadata)
	if err == nil {
		t.Fatal("expected the injected fuse ensure failure to propagate out of the replay, got nil")
	}
	if !strings.Contains(err.Error(), "injected fuse ensure failure") {
		t.Fatalf("expected the injected fuse ensure failure, got %q", err)
	}

	// Both entries must still be on record. The pinned failure mode: an
	// in-lock write that REPLACED the record would leave only the filestore
	// entry behind; the truncated record would stop counting the s3
	// reference, and the reclaimer would reclaim a running box's live mount.
	// Presence is asserted (through the folding reader) rather than an exact
	// shape: the reader legitimately re-folds the legacy paths field into
	// extra s3 entries, so the entry count is not the contract here.
	record, err := c.readBoxVolumeMountRecord("abc123def456")
	if err != nil {
		t.Fatalf("readBoxVolumeMountRecord failed: %v", err)
	}
	var haveFilestore, haveS3 bool
	for _, entry := range record.Entries {
		if entry.Backend == volumeBackendFilestore && entry.DataDir == dataDir && entry.FilestoreInstance == "ml-scratch" {
			haveFilestore = true
		}
		if entry.Backend == volumeBackendS3 && entry.RootPath == s3Root {
			haveS3 = true
		}
	}
	if !haveFilestore || !haveS3 {
		t.Errorf("record after the failed replay = %#v; want both the filestore entry (dataDir %s) and the s3 entry (rootPath %s) kept", record.Entries, dataDir, s3Root)
	}
}

// The other half of the replay contract: when every volume's preparation
// succeeds, the replay ends with a full record rewrite, so the record ends up
// exactly matching the metadata — not a merge of the metadata and whatever the
// record happened to carry. The stale filestore entry seeded below must be
// gone after the replay.
func TestStartReplayRewritesTheFullRecord(t *testing.T) {
	ctx := context.Background()
	base := t.TempDir()
	useVolumeMountBasePath(t, base)

	c := filestoreTestClient(t)
	c.volumeBackend = volumeBackendS3
	installFakeFilestoreMounts(t, c)
	// Every probe answers mounted. The object-storage FUSE mount exec runs
	// through cmd.Run, not the testMountRunner seam, so the fake mount marking can
	// never close the loop with the fake probe for it — "already mounted" is
	// the only host-independent way through.
	c.testProbeRunner = func(context.Context, string) (bool, error) { return true, nil }

	fsRoot := filepath.Join(base, filestoreMountPrefix+"ml-scratch")
	s3Root := filepath.Join(base, volumeMountPrefix+"vol-x")

	// A stale entry from the box's earlier life: the full rewrite must drop it.
	if err := c.recordBoxVolumeMounts(ctx, "abc123def456", []volumeMount{
		{hostPath: filestoreDataDir(fsRoot, "vol-gone"), mountPath: "/old", rootPath: fsRoot, backend: volumeBackendFilestore, dataDir: filestoreDataDir(fsRoot, "vol-gone"), filestoreInstance: "ml-scratch"},
	}); err != nil {
		t.Fatalf("recordBoxVolumeMounts failed: %v", err)
	}

	metadata := map[string]string{
		"volumes": `[{"volumeId":"vol-ok","mountPath":"/a","filestore":{"instance":"ml-scratch","server":"10.0.0.7","export":"/vol1"}},{"volumeId":"vol-x","mountPath":"/b"}]`,
	}
	if err := c.ensureVolumeMountsFromMetadata(ctx, "abc123def456", metadata); err != nil {
		t.Fatalf("ensureVolumeMountsFromMetadata failed: %v", err)
	}

	// Asserted through a neutral struct, both entries and the legacy paths
	// field: the record's own compat UnmarshalJSON folds paths into entries
	// and would blur the written shape into a different one than the file
	// carries.
	data, err := os.ReadFile(filepath.Join(getVolumeMountRecordDir(), "abc123def456.json"))
	if err != nil {
		t.Fatalf("record file missing: %v", err)
	}
	var written struct {
		Entries []boxVolumeMountEntry `json:"entries"`
		Paths   []string              `json:"paths"`
	}
	if err := json.Unmarshal(data, &written); err != nil {
		t.Fatalf("record does not parse: %v", err)
	}
	want := []boxVolumeMountEntry{
		{Backend: volumeBackendFilestore, RootPath: fsRoot, FilestoreInstance: "ml-scratch", DataDir: filestoreDataDir(fsRoot, "vol-ok")},
		{Backend: volumeBackendS3, RootPath: s3Root},
	}
	if !reflect.DeepEqual(written.Entries, want) {
		t.Errorf("record entries after the replay\n got: %#v\nwant: %#v", written.Entries, want)
	}
	if wantPaths := []string{fsRoot, s3Root}; !reflect.DeepEqual(written.Paths, wantPaths) {
		t.Errorf("record paths = %v, want %v", written.Paths, wantPaths)
	}
}

// The final full-list record write of Create can fail after earlier volumes
// already published their entries in-lock (here: the write seam fails exactly
// that write while the in-lock merge write before it lands through the real
// write path). The failed create must remove the record: no box ever exists to
// destroy, so a surviving entry would count a reference forever and keep the
// NFS mount from ever reclaiming. Same rule as the later-volume-failure path
// above, one step later in Create.
func TestCreateRollsBackTheRecordWhenTheFinalWriteFails(t *testing.T) {
	recorder := spanRecorder(t)
	ctx := context.Background()
	base := t.TempDir()
	useVolumeMountBasePath(t, base)

	c := filestoreTestClient(t)
	installFakeFilestoreMounts(t, c)

	// The seam fails exactly the full-list write (Create's second record
	// write); the in-lock merge write before it must land through the real
	// write path, so the seam removes itself for that one call. The write runs
	// under the instance mutex on this goroutine, so the swap races nothing.
	var writes atomic.Int64
	var finalWriteSpan trace.SpanID
	var seam func(context.Context, string, boxVolumeMountRecord) error
	seam = func(ctx context.Context, boxID string, record boxVolumeMountRecord) error {
		if writes.Add(1) == 2 {
			finalWriteSpan = trace.SpanContextFromContext(ctx).SpanID()
			return fmt.Errorf("injected final record write failure")
		}
		c.writeRecordSeam = nil
		err := c.writeBoxVolumeMountRecord(ctx, boxID, record)
		c.writeRecordSeam = seam
		return err
	}
	c.writeRecordSeam = seam

	outbound := true
	_, _, err := c.Create(ctx, dto.CreateBoxDTO{
		Id:              "abc123def456",
		OutboundEnabled: &outbound,
		Volumes: []dto.VolumeDTO{
			{VolumeId: "vol-ok", MountPath: "/a", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"}},
		},
	})
	if err == nil {
		t.Fatal("expected the injected final record write failure, got nil")
	}
	if !strings.Contains(err.Error(), "injected final record write failure") {
		t.Fatalf("expected the injected write failure, got %q", err)
	}

	// The volume's entry was already on disk inside its instance critical
	// section when the final write failed. The failed create must remove it.
	recordPath := filepath.Join(getVolumeMountRecordDir(), "abc123def456.json")
	if _, statErr := os.Stat(recordPath); !os.IsNotExist(statErr) {
		t.Fatalf("volume mount record survived the failed create: %v", statErr)
	}
	mount := findRecordedSpan(recorder, "box.volume_mount")
	if mount == nil || mount.SpanContext().SpanID() != finalWriteSpan || mount.Status().Code != codes.Error {
		t.Fatal("the volume mount span must cover the failed final write and report its error")
	}
	requireSpanExcludes(t, mount, "injected final record write failure", "10.0.0.7")
}

func TestFilestoreTargetRequiredWhenAlreadyMounted(t *testing.T) {
	for _, ref := range []*dto.FilestoreRef{
		{Instance: "ml", Export: "/vol1"},
		{Instance: "ml", Server: "10.0.0.7"},
	} {
		c := filestoreTestClient(t)
		c.testProbeRunner = func(context.Context, string) (bool, error) { return true, nil }

		err := c.ensureFilestoreMounted(context.Background(), ref, filepath.Join(t.TempDir(), "mounted"), "boxlite-filestore-ml")
		if err == nil || !strings.Contains(err.Error(), "requires both server and export") {
			t.Fatalf("ensureFilestoreMounted with ref %#v returned %v, want missing-target error", ref, err)
		}
	}
}

func TestFilestoreValidatesTargetForEveryReference(t *testing.T) {
	useVolumeMountBasePath(t, t.TempDir())
	c := filestoreTestClient(t)
	fake := installFakeFilestoreMounts(t, c)

	_, err := c.getVolumeMounts(context.Background(), "box1", []dto.VolumeDTO{
		{VolumeId: "vol-a", MountPath: "/a", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"}},
		{VolumeId: "vol-b", MountPath: "/b", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Export: "/vol1"}},
	})
	if err == nil || !strings.Contains(err.Error(), "requires both server and export") {
		t.Fatalf("second reference returned %v, want missing-target error", err)
	}
	if got := fake.mounts.Load(); got != 0 {
		t.Fatalf("mount command ran %d times, want upfront validation to refuse before any mount work", got)
	}
}

func TestFilestoreRejectsConflictingTargetsWithinRequest(t *testing.T) {
	useVolumeMountBasePath(t, t.TempDir())
	c := filestoreTestClient(t)
	fake := installFakeFilestoreMounts(t, c)

	_, err := c.getVolumeMounts(context.Background(), "box1", []dto.VolumeDTO{
		{VolumeId: "vol-a", MountPath: "/a", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"}},
		{VolumeId: "vol-b", MountPath: "/b", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.8", Export: "/vol2"}},
	})
	if err == nil || !strings.Contains(err.Error(), "conflicting filestore target") {
		t.Fatalf("conflicting request returned %v, want conflicting-target error", err)
	}
	if got := fake.mounts.Load(); got != 1 {
		t.Fatalf("conflicting request ran %d mount commands, want only the first target to mount", got)
	}
	if _, statErr := os.Stat(filestoreDataDir(filepath.Join(getVolumeMountBasePath(), filestoreMountPrefix+"ml-scratch"), "vol-b")); !os.IsNotExist(statErr) {
		t.Fatalf("conflicting reference prepared its data directory: %v", statErr)
	}
}

func TestFilestoreRejectsReusingDifferentTarget(t *testing.T) {
	useVolumeMountBasePath(t, t.TempDir())
	c := filestoreTestClient(t)
	fake := installFakeFilestoreMounts(t, c)

	first := dto.VolumeDTO{VolumeId: "vol-a", MountPath: "/a", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"}}
	if _, err := c.getVolumeMounts(context.Background(), "box1", []dto.VolumeDTO{first}); err != nil {
		t.Fatalf("first mount failed: %v", err)
	}

	second := dto.VolumeDTO{VolumeId: "vol-b", MountPath: "/b", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.8", Export: "/vol1"}}
	_, err := c.getVolumeMounts(context.Background(), "box2", []dto.VolumeDTO{second})
	if err == nil || !strings.Contains(err.Error(), "mount target mismatch") {
		t.Fatalf("changed target returned %v, want mount target mismatch", err)
	}
	if got := fake.mounts.Load(); got != 1 {
		t.Fatalf("changed target ran %d mount commands, want reuse without remounting", got)
	}
}

func TestCreateRollbackReclaimsAfterCancellation(t *testing.T) {
	useVolumeMountBasePath(t, t.TempDir())
	c := filestoreTestClient(t)
	fake := installFakeFilestoreMounts(t, c)
	umountLogPath := installFakeUmount(t)
	probe := c.testProbeRunner
	c.testProbeRunner = func(ctx context.Context, path string) (bool, error) {
		if err := ctx.Err(); err != nil {
			return false, err
		}
		return probe(ctx, path)
	}
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	var seam func(context.Context, string, boxVolumeMountRecord) error
	seam = func(ctx context.Context, boxID string, record boxVolumeMountRecord) error {
		c.writeRecordSeam = nil
		err := c.writeBoxVolumeMountRecord(ctx, boxID, record)
		c.writeRecordSeam = seam
		cancel()
		return err
	}
	c.writeRecordSeam = seam
	outbound := true

	_, _, err := c.Create(ctx, dto.CreateBoxDTO{
		Id: "abc123def456", OutboundEnabled: &outbound,
		Volumes: []dto.VolumeDTO{
			{VolumeId: "vol-ok", MountPath: "/a", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"}},
			{VolumeId: "vol-clash", MountPath: "/b", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.8", Export: "/vol2"}},
		},
	})
	if err == nil || !strings.Contains(err.Error(), "conflicting filestore target") {
		t.Fatalf("Create returned %v, want the second volume's conflicting-target failure", err)
	}
	root := filepath.Join(getVolumeMountBasePath(), filestoreMountPrefix+"ml-scratch")
	if got, want := commandLog(t, umountLogPath), []string{root}; !reflect.DeepEqual(got, want) {
		t.Fatalf("umount log after cancelled rollback = %v, want %v (mounts=%d)", got, want, fake.mounts.Load())
	}
}

func TestCreateReclaimsMountAfterLatePreparationCompletes(t *testing.T) {
	useVolumeMountBasePath(t, t.TempDir())
	c := filestoreTestClient(t)
	installFakeFilestoreMounts(t, c)
	umountLogPath := installFakeUmount(t)
	started := make(chan struct{})
	release := make(chan struct{})
	c.prepareRunner = func(string) error {
		close(started)
		<-release
		return nil
	}

	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan error, 1)
	outbound := true
	go func() {
		_, _, err := c.Create(ctx, dto.CreateBoxDTO{
			Id: "abc123def456", OutboundEnabled: &outbound,
			Volumes: []dto.VolumeDTO{{
				VolumeId: "vol1", MountPath: "/data", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"},
			}},
		})
		done <- err
	}()
	<-started
	cancel()
	select {
	case err := <-done:
		if err == nil || !strings.Contains(err.Error(), "context canceled") {
			t.Fatalf("cancelled Create returned %v, want context cancellation", err)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("Create did not return after cancellation")
	}

	close(release)
	root := filepath.Join(getVolumeMountBasePath(), filestoreMountPrefix+"ml-scratch")
	deadline := time.Now().Add(12 * time.Second)
	for !reflect.DeepEqual(commandLog(t, umountLogPath), []string{root}) && time.Now().Before(deadline) {
		time.Sleep(10 * time.Millisecond)
	}
	if got, want := commandLog(t, umountLogPath), []string{root}; !reflect.DeepEqual(got, want) {
		t.Fatalf("umount log after late preparation = %v, want %v", got, want)
	}
}

func TestCreateReclaimsLateFirstMountAfterCancellation(t *testing.T) {
	useVolumeMountBasePath(t, t.TempDir())
	c := filestoreTestClient(t)
	fake := installFakeFilestoreMounts(t, c)
	umountLogPath := installFakeUmount(t)
	started := make(chan struct{})
	release := make(chan struct{})
	c.testMountRunner = func(cmd *exec.Cmd) error {
		fake.mounts.Add(1)
		close(started)
		<-release
		fake.mu.Lock()
		fake.mounted[cmd.Args[len(cmd.Args)-1]] = true
		fake.mu.Unlock()
		return nil
	}

	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan error, 1)
	outbound := true
	go func() {
		_, _, err := c.Create(ctx, dto.CreateBoxDTO{
			Id: "abc123def456", OutboundEnabled: &outbound,
			Volumes: []dto.VolumeDTO{{
				VolumeId: "vol1", MountPath: "/data", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"},
			}},
		})
		done <- err
	}()
	<-started
	cancel()
	select {
	case err := <-done:
		if err == nil || !strings.Contains(err.Error(), "context canceled") {
			t.Fatalf("cancelled Create returned %v, want context cancellation", err)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("Create did not return after cancellation")
	}

	close(release)
	root := filepath.Join(getVolumeMountBasePath(), filestoreMountPrefix+"ml-scratch")
	deadline := time.Now().Add(12 * time.Second)
	for !reflect.DeepEqual(commandLog(t, umountLogPath), []string{root}) && time.Now().Before(deadline) {
		time.Sleep(10 * time.Millisecond)
	}
	if got, want := commandLog(t, umountLogPath), []string{root}; !reflect.DeepEqual(got, want) {
		entries, recordErr := os.ReadDir(getVolumeMountRecordDir())
		mounted, probeErr := c.probeMounted(context.Background(), root)
		t.Fatalf("umount log after late mount completion = %v, want %v (pending=%v, records=%v, recordErr=%v, mounted=%v, probeErr=%v, PATH=%s)", got, want, c.checkVolumeOperation(filestoreMountPrefix+"ml-scratch"), entries, recordErr, mounted, probeErr, os.Getenv("PATH"))
	}
}

func TestObjectStorageReplayRepairsMalformedRecord(t *testing.T) {
	useVolumeMountBasePath(t, t.TempDir())
	c := filestoreTestClient(t)
	boxID := "abc123def456"
	if err := os.MkdirAll(getVolumeMountRecordDir(), 0755); err != nil {
		t.Fatalf("create record directory: %v", err)
	}
	if err := os.WriteFile(filepath.Join(getVolumeMountRecordDir(), boxID+".json"), []byte("not-json"), 0600); err != nil {
		t.Fatalf("write malformed record: %v", err)
	}
	c.testProbeRunner = func(context.Context, string) (bool, error) { return true, nil }
	c.clearPublishedRunner = func() error { return errors.New("injected stop after record write") }
	var repaired *boxVolumeMountRecord
	var seam func(context.Context, string, boxVolumeMountRecord) error
	seam = func(ctx context.Context, id string, record boxVolumeMountRecord) error {
		repaired = &record
		c.writeRecordSeam = nil
		err := c.writeBoxVolumeMountRecord(ctx, id, record)
		c.writeRecordSeam = seam
		return err
	}
	c.writeRecordSeam = seam

	outbound := true
	_, _, err := c.Create(context.Background(), dto.CreateBoxDTO{
		Id: boxID, OutboundEnabled: &outbound,
		Volumes: []dto.VolumeDTO{{VolumeId: "vol-object", MountPath: "/data"}},
	})
	if err == nil || !strings.Contains(err.Error(), "injected stop after record write") {
		t.Fatalf("object-storage replay returned %v, want the post-record-write error", err)
	}
	if repaired == nil {
		t.Fatal("object-storage replay did not replace the malformed record")
	}
	root := filepath.Join(getVolumeMountBasePath(), volumeMountPrefix+"vol-object")
	if len(repaired.Entries) != 1 || repaired.Entries[0].RootPath != root {
		t.Fatalf("repaired record = %#v, want only the object-storage root %q", repaired.Entries, root)
	}
	persisted, readErr := c.readBoxVolumeMountRecord(boxID)
	if readErr != nil || len(persisted.Entries) != 1 || persisted.Entries[0].RootPath != root {
		t.Fatalf("record after ClearPublished failure = %#v, %v; want the repaired object-storage record to survive", persisted.Entries, readErr)
	}
}

func TestObjectStorageReplayKeepsRecordWhenNativeIDResolutionFails(t *testing.T) {
	useVolumeMountBasePath(t, t.TempDir())
	c := filestoreTestClient(t)
	c.testProbeRunner = func(context.Context, string) (bool, error) { return true, nil }
	boxID := "abc123def456"
	root := filepath.Join(getVolumeMountBasePath(), volumeMountPrefix+"vol-object")
	if err := c.recordBoxVolumeMounts(context.Background(), boxID, []volumeMount{{
		hostPath: root, mountPath: "/data", rootPath: root, backend: volumeBackendS3,
	}}); err != nil {
		t.Fatal(err)
	}
	journalPath := filepath.Join(c.homeDir, "work", "checkpoint-operations", fmt.Sprintf("%x", sha256.Sum256([]byte(boxID)))+".json")
	var seam func(context.Context, string, boxVolumeMountRecord) error
	seam = func(ctx context.Context, id string, record boxVolumeMountRecord) error {
		c.writeRecordSeam = nil
		err := c.writeBoxVolumeMountRecord(ctx, id, record)
		c.writeRecordSeam = seam
		if err != nil {
			return err
		}
		return os.WriteFile(journalPath, []byte("not-json"), 0600)
	}
	c.writeRecordSeam = seam
	outbound := true

	_, _, err := c.Create(context.Background(), dto.CreateBoxDTO{
		Id: boxID, OutboundEnabled: &outbound,
		Volumes: []dto.VolumeDTO{{VolumeId: "vol-object", MountPath: "/data"}},
	})
	if err == nil {
		t.Fatal("Create succeeded despite the malformed native-ID journal")
	}
	journal, journalErr := os.ReadFile(journalPath)
	if journalErr != nil || string(journal) != "not-json" {
		t.Fatalf("native-ID corruption was not injected at %s: %q, %v; Create error = %v", journalPath, journal, journalErr, err)
	}
	persisted, readErr := c.readBoxVolumeMountRecord(boxID)
	if readErr != nil || len(persisted.Entries) != 1 || persisted.Entries[0].RootPath != root {
		t.Fatalf("record after native-ID failure = %#v, %v; Create error = %v; want the object-storage reference to survive", persisted.Entries, readErr, err)
	}
}

func TestStartReturnsFilestorePreparationFailureBeforeBoxLookup(t *testing.T) {
	useVolumeMountBasePath(t, t.TempDir())
	var nativeCalls atomic.Int32
	c := checkpointRESTClient(t, func(w http.ResponseWriter, _ *http.Request) {
		nativeCalls.Add(1)
		http.Error(w, "native box lookup reached", http.StatusInternalServerError)
	})
	c.volumeMutexes = make(map[string]*sync.Mutex)
	installFakeFindmnt(t, "10.0.0.7:/vol1")
	c.testProbeRunner = func(context.Context, string) (bool, error) { return true, nil }
	metadata := map[string]string{
		"volumes": `[{"volumeId":"vol-a","mountPath":"/data","filestore":{"instance":"ml-scratch","server":"10.0.0.8","export":"/vol2"}}]`,
	}

	_, err := c.Start(context.Background(), "abc123def456", dto.StartBoxOptions{Metadata: metadata})
	if err == nil || !strings.Contains(err.Error(), "mount target mismatch") {
		t.Fatalf("Start returned %v, want the Filestore target mismatch", err)
	}
	if got := nativeCalls.Load(); got != 0 {
		t.Fatalf("Start made %d native box calls after the Filestore failure", got)
	}
}

func TestStartRejectsRecordedFilestoreWithoutReference(t *testing.T) {
	useVolumeMountBasePath(t, t.TempDir())
	var nativeCalls atomic.Int32
	c := checkpointRESTClient(t, func(w http.ResponseWriter, _ *http.Request) {
		nativeCalls.Add(1)
		http.Error(w, "native box lookup reached", http.StatusInternalServerError)
	})
	if err := c.recordBoxVolumeMounts(context.Background(), "abc123def456", []volumeMount{{
		rootPath:          filepath.Join(getVolumeMountBasePath(), filestoreMountPrefix+"ml-scratch"),
		dataDir:           filestoreDataDir(filepath.Join(getVolumeMountBasePath(), filestoreMountPrefix+"ml-scratch"), "vol-a"),
		backend:           volumeBackendFilestore,
		filestoreInstance: "ml-scratch",
	}}); err != nil {
		t.Fatalf("recordBoxVolumeMounts failed: %v", err)
	}
	c.testProbeRunner = func(context.Context, string) (bool, error) {
		return false, errors.New("object-storage fallback must not run")
	}
	metadata := map[string]string{
		"volumes": `[{"volumeId":"vol-a","mountPath":"/data"}]`,
	}

	_, err := c.Start(context.Background(), "abc123def456", dto.StartBoxOptions{Metadata: metadata})
	if err == nil || !strings.Contains(err.Error(), "FILESTORE_VOLUME_REFERENCE_MISSING") {
		t.Fatalf("Start returned %v, want a missing Filestore reference error", err)
	}
	if !isFilestoreVolumePreparationError(err) {
		t.Fatalf("Start returned an untyped error: %v", err)
	}
	if got := nativeCalls.Load(); got != 0 {
		t.Fatalf("Start made %d native box calls after the missing Filestore reference", got)
	}
}

func TestStartRejectsUnreadableVolumeMountRecord(t *testing.T) {
	useVolumeMountBasePath(t, t.TempDir())
	var nativeCalls atomic.Int32
	c := checkpointRESTClient(t, func(w http.ResponseWriter, _ *http.Request) {
		nativeCalls.Add(1)
		http.Error(w, "native box lookup reached", http.StatusInternalServerError)
	})
	boxID := "abc123def456"
	if err := os.MkdirAll(getVolumeMountRecordDir(), 0755); err != nil {
		t.Fatalf("create record directory: %v", err)
	}
	if err := os.WriteFile(filepath.Join(getVolumeMountRecordDir(), boxID+".json"), []byte("not-json"), 0600); err != nil {
		t.Fatalf("write malformed record: %v", err)
	}
	c.testProbeRunner = func(context.Context, string) (bool, error) {
		return false, errors.New("object-storage fallback must not run")
	}
	metadata := map[string]string{
		"volumes": `[{"volumeId":"vol-a","mountPath":"/data"}]`,
	}

	_, err := c.Start(context.Background(), boxID, dto.StartBoxOptions{Metadata: metadata})
	if err == nil || !strings.Contains(err.Error(), "FILESTORE_VOLUME_RECORD_UNREADABLE") {
		t.Fatalf("Start returned %v, want an unreadable volume record error", err)
	}
	if !isFilestoreVolumePreparationError(err) {
		t.Fatalf("Start returned an untyped error: %v", err)
	}
	if got := nativeCalls.Load(); got != 0 {
		t.Fatalf("Start made %d native box calls after the unreadable volume record", got)
	}
}

func TestStartPreservesObjectStorageMountFallback(t *testing.T) {
	useVolumeMountBasePath(t, t.TempDir())
	var nativeCalls atomic.Int32
	c := checkpointRESTClient(t, func(w http.ResponseWriter, _ *http.Request) {
		nativeCalls.Add(1)
		http.Error(w, "native box lookup reached", http.StatusInternalServerError)
	})
	c.testProbeRunner = func(context.Context, string) (bool, error) {
		return false, errors.New("injected object-storage preparation failure")
	}
	metadata := map[string]string{
		"volumes": `[{"volumeId":"vol-object","mountPath":"/data"}]`,
	}

	_, err := c.Start(context.Background(), "abc123def456", dto.StartBoxOptions{Metadata: metadata})
	if err == nil || strings.Contains(err.Error(), "injected object-storage preparation failure") {
		t.Fatalf("Start returned %v, want native lookup after the object-storage fallback", err)
	}
	if got := nativeCalls.Load(); got == 0 {
		t.Fatal("object-storage preparation failure blocked the native box lookup")
	}
}

func TestFilestoreMountTimeoutBlocksRetryUntilCompletion(t *testing.T) {
	useVolumeMountBasePath(t, t.TempDir())
	c := filestoreTestClient(t)
	fake := installFakeFilestoreMounts(t, c)
	started := make(chan struct{})
	release := make(chan struct{})
	c.testMountRunner = func(cmd *exec.Cmd) error {
		fake.mounts.Add(1)
		close(started)
		<-release
		fake.mu.Lock()
		fake.mounted[cmd.Args[len(cmd.Args)-1]] = true
		fake.mu.Unlock()
		return nil
	}

	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan error, 1)
	go func() {
		_, err := c.getVolumeMounts(ctx, "box1", []dto.VolumeDTO{{
			VolumeId: "vol1", MountPath: "/data", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"},
		}})
		done <- err
	}()
	<-started
	cancel()
	select {
	case err := <-done:
		if err == nil || !strings.Contains(err.Error(), "context canceled") {
			t.Fatalf("cancelled mount returned %v, want context cancellation", err)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("mount caller did not return after cancellation")
	}

	_, err := c.getVolumeMounts(context.Background(), "box2", []dto.VolumeDTO{{
		VolumeId: "vol2", MountPath: "/data", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"},
	}})
	if err == nil || !strings.Contains(err.Error(), "still in flight") {
		t.Fatalf("retry while mount was running returned %v, want pending-operation error", err)
	}
	if got := fake.mounts.Load(); got != 1 {
		t.Fatalf("retry started %d mount processes, want only the original", got)
	}

	close(release)
	deadline := time.Now().Add(2 * time.Second)
	for c.checkVolumeOperation("boxlite-filestore-ml-scratch") != nil && time.Now().Before(deadline) {
		time.Sleep(10 * time.Millisecond)
	}
	if err := c.checkVolumeOperation("boxlite-filestore-ml-scratch"); err != nil {
		t.Fatalf("pending marker survived mount completion: %v", err)
	}
	if _, err := c.getVolumeMounts(context.Background(), "box3", []dto.VolumeDTO{{
		VolumeId: "vol3", MountPath: "/data", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"},
	}}); err != nil {
		t.Fatalf("retry after mount completion failed: %v", err)
	}
}

func TestFilestorePreparationTimeoutBlocksRetryUntilCompletion(t *testing.T) {
	useVolumeMountBasePath(t, t.TempDir())
	installFakeFindmnt(t, "10.0.0.7:/vol1")
	// The late completion reclaims the mount after the caller returns. Keep the
	// test's mount root installed until that goroutine has exited.
	synctest.Test(t, checkFilestorePreparationTimeout)
}

func checkFilestorePreparationTimeout(t *testing.T) {
	c := filestoreTestClient(t)
	c.testProbeRunner = func(context.Context, string) (bool, error) { return true, nil }
	started := make(chan struct{})
	release := make(chan struct{})
	var prepares atomic.Int64
	c.prepareRunner = func(string) error {
		prepares.Add(1)
		close(started)
		<-release
		return nil
	}

	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan error, 1)
	go func() {
		_, err := c.getVolumeMounts(ctx, "box1", []dto.VolumeDTO{{
			VolumeId: "vol1", MountPath: "/data", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"},
		}})
		done <- err
	}()
	<-started
	cancel()
	select {
	case err := <-done:
		if err == nil || !strings.Contains(err.Error(), "context canceled") {
			t.Fatalf("cancelled preparation returned %v, want context cancellation", err)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("preparation caller did not return after cancellation")
	}

	_, err := c.getVolumeMounts(context.Background(), "box2", []dto.VolumeDTO{{
		VolumeId: "vol2", MountPath: "/data", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"},
	}})
	if err == nil || !strings.Contains(err.Error(), "still in flight") {
		t.Fatalf("retry while preparation was running returned %v, want pending-operation error", err)
	}
	if got := prepares.Load(); got != 1 {
		t.Fatalf("retry started %d preparations, want only the original", got)
	}
	close(release)
}

func TestCreateReplayRestoresPriorRecordOnFailure(t *testing.T) {
	ctx := context.Background()
	useVolumeMountBasePath(t, t.TempDir())
	c := filestoreTestClient(t)
	installFakeFilestoreMounts(t, c)
	boxID := "abc123def456"
	root := filepath.Join(getVolumeMountBasePath(), filestoreMountPrefix+"ml-scratch")
	dataDir := filestoreDataDir(root, "vol-ok")
	s3Root := filepath.Join(getVolumeMountBasePath(), volumeMountPrefix+"vol-existing")
	if err := c.recordBoxVolumeMounts(ctx, boxID, []volumeMount{
		{hostPath: dataDir, mountPath: "/a", rootPath: root, backend: volumeBackendFilestore, dataDir: dataDir, filestoreInstance: "ml-scratch"},
		{hostPath: s3Root, mountPath: "/b", rootPath: s3Root, backend: volumeBackendS3},
	}); err != nil {
		t.Fatalf("failed to seed existing record: %v", err)
	}

	outbound := true
	_, _, err := c.Create(ctx, dto.CreateBoxDTO{
		Id: boxID, OutboundEnabled: &outbound,
		Volumes: []dto.VolumeDTO{
			{VolumeId: "vol-ok", MountPath: "/a", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"}},
			{VolumeId: "../escape", MountPath: "/b", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"}},
		},
	})
	if err == nil || !strings.Contains(err.Error(), "invalid volume id") {
		t.Fatalf("replay returned %v, want volume shape failure", err)
	}

	record, readErr := c.readBoxVolumeMountRecord(boxID)
	if readErr != nil {
		t.Fatalf("existing record was not restored: %v", readErr)
	}
	var haveFilestore, haveS3 bool
	for _, entry := range record.Entries {
		if entry.Backend == volumeBackendFilestore && entry.DataDir == dataDir {
			haveFilestore = true
		}
		if entry.Backend == volumeBackendS3 && entry.RootPath == s3Root {
			haveS3 = true
		}
	}
	if !haveFilestore || !haveS3 {
		t.Fatalf("restored record = %#v, want both previous references", record.Entries)
	}
}

func TestCreateReplayDoesNotReclaimWhenRecordRollbackFails(t *testing.T) {
	ctx := context.Background()
	useVolumeMountBasePath(t, t.TempDir())
	c := filestoreTestClient(t)
	installFakeFilestoreMounts(t, c)
	umountLogPath := installFakeUmount(t)
	boxID := "abc123def456"
	root := filepath.Join(getVolumeMountBasePath(), filestoreMountPrefix+"ml-scratch")
	dataDir := filestoreDataDir(root, "vol-ok")
	if err := c.recordBoxVolumeMounts(ctx, boxID, []volumeMount{
		{hostPath: dataDir, mountPath: "/a", rootPath: root, backend: volumeBackendFilestore, dataDir: dataDir, filestoreInstance: "ml-scratch"},
	}); err != nil {
		t.Fatalf("failed to seed existing record: %v", err)
	}

	recordPath := filepath.Join(getVolumeMountRecordDir(), boxID+".json")
	var writes atomic.Int64
	restoreLost := false
	var seam func(context.Context, string, boxVolumeMountRecord) error
	seam = func(ctx context.Context, boxID string, record boxVolumeMountRecord) error {
		if writes.Add(1) == 2 {
			if err := os.Remove(recordPath); err != nil {
				return err
			}
			restoreLost = true
			return errors.New("injected record rollback failure")
		}
		c.writeRecordSeam = nil
		err := c.writeBoxVolumeMountRecord(ctx, boxID, record)
		c.writeRecordSeam = seam
		return err
	}
	c.writeRecordSeam = seam

	outbound := true
	_, _, err := c.Create(ctx, dto.CreateBoxDTO{
		Id: boxID, OutboundEnabled: &outbound,
		Volumes: []dto.VolumeDTO{
			{VolumeId: "vol-ok", MountPath: "/a", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"}},
			{VolumeId: "vol-clash", MountPath: "/b", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.8", Export: "/vol2"}},
		},
	})
	if err == nil || !strings.Contains(err.Error(), "conflicting filestore target") {
		t.Fatalf("replay returned %v, want conflicting-target failure", err)
	}
	if !restoreLost {
		t.Fatal("test did not reach the lost prior-record rollback failure")
	}
	if got := commandLog(t, umountLogPath); got != nil {
		t.Errorf("record rollback failure allowed umount of %v while references could not be verified", got)
	}
	if _, statErr := os.Stat(root); statErr != nil {
		t.Errorf("active filestore root was removed after record rollback failure: %v", statErr)
	}
}

func TestCreateRollsBackRecordWhenNativeIDResolutionFails(t *testing.T) {
	ctx := context.Background()
	useVolumeMountBasePath(t, t.TempDir())
	c := filestoreTestClient(t)
	fake := installFakeFilestoreMounts(t, c)
	boxID := "abc123def456"
	journalPath := filepath.Join(c.homeDir, "work", "checkpoint-operations", fmt.Sprintf("%x", sha256.Sum256([]byte(boxID)))+".json")
	c.testMountRunner = func(cmd *exec.Cmd) error {
		fake.mounts.Add(1)
		fake.mu.Lock()
		fake.mounted[cmd.Args[len(cmd.Args)-1]] = true
		fake.mu.Unlock()
		return os.WriteFile(journalPath, []byte("not-json"), 0600)
	}

	outbound := true
	_, _, err := c.Create(ctx, dto.CreateBoxDTO{
		Id: boxID, OutboundEnabled: &outbound,
		Volumes: []dto.VolumeDTO{{
			VolumeId: "vol1", MountPath: "/data", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"},
		}},
	})
	if err == nil {
		t.Fatal("expected native ID resolution to fail on the damaged journal")
	}
	if _, statErr := os.Stat(filepath.Join(getVolumeMountRecordDir(), boxID+".json")); !os.IsNotExist(statErr) {
		t.Fatalf("volume record survived native ID resolution failure: %v", statErr)
	}
}

func TestCreateRollsBackRecordWhenClearPublishedFails(t *testing.T) {
	ctx := context.Background()
	useVolumeMountBasePath(t, t.TempDir())
	c := filestoreTestClient(t)
	installFakeFilestoreMounts(t, c)
	c.clearPublishedRunner = func() error { return errors.New("injected clear-published failure") }
	boxID := "abc123def456"
	outbound := true

	_, _, err := c.Create(ctx, dto.CreateBoxDTO{
		Id: boxID, OutboundEnabled: &outbound,
		Volumes: []dto.VolumeDTO{{
			VolumeId: "vol1", MountPath: "/data", Filestore: &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"},
		}},
	})
	if err == nil || !strings.Contains(err.Error(), "injected clear-published failure") {
		t.Fatalf("Create returned %v, want clear-published failure", err)
	}
	if _, statErr := os.Stat(filepath.Join(getVolumeMountRecordDir(), boxID+".json")); !os.IsNotExist(statErr) {
		t.Fatalf("volume record survived clear-published failure: %v", statErr)
	}
}
