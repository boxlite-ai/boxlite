//go:build boxlite_dev && boxlite_integration

package archive_test

import (
	"context"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
	"testing"
	"time"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
)

const (
	ckptDiskSentinelPath  = "/var/tmp/ckpt_disk_sentinel"
	ckptRAMMountPath      = "/dev/shm"
	ckptRAMSentinelPath   = "/dev/shm/ckpt_ram_sentinel"
	ckptPIDFile           = "/tmp/ckpt_pid"
	ckptTickFile          = "/tmp/ckpt_tick"
	ckptRestoredDiskMark  = "/var/tmp/ckpt_restored_only"
	ckptRestoredRAMMark   = "/dev/shm/ckpt_ram_restored_only"
	ckptSourceDiskMark    = "/var/tmp/ckpt_source_only"
	ckptSourceRAMMark     = "/dev/shm/ckpt_ram_source_only"
	ckptDiskSentinelValue = "disk-sentinel-v1"
	ckptRAMSentinelValue  = "ram-sentinel-v1"
)

type fullCheckpointFixture struct {
	t          *testing.T
	ctx        context.Context
	runtime    *boxlite.Runtime
	source     *boxlite.Box
	restored   *boxlite.Box
	sourceID   string
	restoredID string
}

// TestIntegrationFullMemoryCheckpointCrossBoxRestore verifies exporting a
// full memory checkpoint from a running Native VMM box and restoring it into a
// new box with preserved RAM, disk, live process state, and bidirectional
// isolation.
func TestIntegrationFullMemoryCheckpointCrossBoxRestore(t *testing.T) {
	kernelPath := requireFullCheckpointEnv(t)

	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Minute)
	defer cancel()

	fixture := newFullCheckpointFixture(t, ctx)

	adv, err := boxlite.NewAdvancedBoxOptions()
	if err != nil {
		t.Fatalf("NewAdvancedBoxOptions: %v", err)
	}
	defer adv.Close()
	if err := adv.SetVmm(boxlite.VmmNative); err != nil {
		t.Fatalf("SetVmm(native): %v", err)
	}
	if err := adv.SetKernelPath(kernelPath); err != nil {
		t.Fatalf("SetKernelPath(%q): %v", kernelPath, err)
	}

	source, err := fixture.runtime.Create(
		ctx,
		"alpine:latest",
		boxlite.WithName("ckpt-source"),
		boxlite.WithCPUs(1),
		boxlite.WithMemory(512),
		boxlite.WithDiskSize(2),
		boxlite.WithAutoRemove(false),
		boxlite.WithAdvancedOptions(adv),
	)
	fixture.source = source
	if err != nil {
		t.Fatalf("Create source box: %v", err)
	}
	fixture.sourceID = source.ID()
	if fixture.sourceID == "" {
		t.Fatal("source box ID is empty")
	}

	if err := source.Start(ctx); err != nil {
		t.Fatalf("Start source box: %v", err)
	}
	assertBoxState(t, ctx, source, boxlite.StateRunning, "source after start")

	// Confirm /dev/shm is tmpfs, then write disk/RAM sentinels and start a live ticking worker.
	ramMountCheck := fmt.Sprintf(
		"found=0; "+
			"while read -r _ mnt fstype _; do "+
			"if [ \"$mnt\" = \"%s\" ] && [ \"$fstype\" = \"tmpfs\" ]; then "+
			"found=1; break; "+
			"fi; "+
			"done < /proc/mounts; "+
			"test \"$found\" -eq 1",
		ckptRAMMountPath,
	)
	mustShell(t, ctx, source, "verify /dev/shm is tmpfs", ramMountCheck)

	setupScript := fmt.Sprintf(
		"printf '%%s' '%s' > %s && sync && "+
			"printf '%%s' '%s' > %s || exit 1\n"+
			"sh -c 'echo $$ > %s; i=0; while true; do i=$((i+1)); echo \"$i\" > %s.tmp && mv %s.tmp %s; sleep 0.2; done' "+
			"</dev/null >/dev/null 2>&1 &",
		ckptDiskSentinelValue,
		ckptDiskSentinelPath,
		ckptRAMSentinelValue,
		ckptRAMSentinelPath,
		ckptPIDFile,
		ckptTickFile,
		ckptTickFile,
		ckptTickFile,
	)
	mustShell(t, ctx, source, "seed sentinels and start tick worker", setupScript)

	waitScript := fmt.Sprintf(
		"i=0; while [ \"$i\" -lt 50 ]; do "+
			"if [ -s %s ] && [ -s %s ]; then "+
			"pid=$(cat %s); tick=$(cat %s); "+
			"if [ -d \"/proc/$pid\" ] && [ \"$tick\" -ge 2 ]; then "+
			"printf '%%s %%s' \"$pid\" \"$tick\"; exit 0; "+
			"fi; "+
			"fi; "+
			"i=$((i+1)); sleep 0.1; "+
			"done; "+
			"exit 1",
		ckptPIDFile,
		ckptTickFile,
		ckptPIDFile,
		ckptTickFile,
	)
	snapshotState := mustShell(t, ctx, source, "wait for worker tick >= 2", waitScript)
	parts := strings.Fields(snapshotState)
	if len(parts) != 2 {
		t.Fatalf("unexpected snapshot state %q", snapshotState)
	}
	srcPID := mustParseUint(t, parts[0], "source pid")
	tickBeforeExport := mustParseUint(t, parts[1], "source tick")
	if tickBeforeExport < 2 {
		t.Fatalf("expected tick >= 2, got %d", tickBeforeExport)
	}

	srcProcState := strings.TrimSpace(mustShell(t, ctx, source, "verify source worker alive", workerLivenessScript(srcPID)))
	if srcProcState == "Z" {
		t.Fatalf("source worker PID %d is a zombie before export", srcPID)
	}

	// Export a full memory checkpoint while Box A is running.
	exportDir := t.TempDir()
	archivePath, err := source.ExportWithOptions(ctx, exportDir, boxlite.ExportOptions{IncludeMemory: true})
	if err != nil {
		t.Fatalf("ExportWithOptions(IncludeMemory=true): %v", err)
	}
	archivePath = filepath.Clean(archivePath)
	if filepath.Dir(archivePath) != filepath.Clean(exportDir) {
		t.Fatalf("archive path %q is outside export dir %q", archivePath, exportDir)
	}
	archiveInfo, err := os.Stat(archivePath)
	if err != nil {
		t.Fatalf("stat archive %q: %v", archivePath, err)
	}
	if !archiveInfo.Mode().IsRegular() || archiveInfo.Size() == 0 {
		t.Fatalf("archive %q must be a non-empty regular file (mode=%v size=%d)", archivePath, archiveInfo.Mode(), archiveInfo.Size())
	}
	if filepath.Ext(archivePath) != ".boxlite" {
		t.Fatalf("archive %q does not use .boxlite extension", archivePath)
	}

	// Source Box A must remain running with the worker alive after export.
	assertBoxState(t, ctx, source, boxlite.StateRunning, "source after export")
	srcAfterExport := strings.TrimSpace(mustShell(t, ctx, source, "verify source worker alive after export", workerLivenessScript(srcPID)))
	if srcAfterExport == "Z" {
		t.Fatalf("source worker PID %d is a zombie after export", srcPID)
	}

	// Import into a new Box B and start it.
	restored, err := fixture.runtime.Import(ctx, archivePath, "restored-box")
	fixture.restored = restored
	if err != nil {
		t.Fatalf("Import full checkpoint archive: %v", err)
	}
	fixture.restoredID = restored.ID()
	if fixture.restoredID == "" {
		t.Fatal("restored box ID is empty")
	}
	if fixture.restoredID == fixture.sourceID {
		t.Fatalf("Import reused source box ID %q", fixture.sourceID)
	}
	if restored.Name() != "restored-box" {
		t.Fatalf("restored name = %q, want %q", restored.Name(), "restored-box")
	}

	if err := restored.Start(ctx); err != nil {
		t.Fatalf("Start restored box: %v", err)
	}
	assertBoxState(t, ctx, restored, boxlite.StateRunning, "restored after start")

	// Verify restored process, RAM sentinel, disk sentinel, and live tick progression.
	restoredProcState := strings.TrimSpace(mustShell(t, ctx, restored, "verify restored worker alive", workerLivenessScript(srcPID)))
	if restoredProcState == "Z" {
		t.Fatalf("restored worker PID %d is a zombie", srcPID)
	}
	restoredPID := mustParseUint(t, strings.TrimSpace(mustShell(t, ctx, restored, "read restored pid", "cat "+ckptPIDFile)), "restored pid")
	if restoredPID != srcPID {
		t.Fatalf("restored pid = %d, want %d", restoredPID, srcPID)
	}
	restoredRAM := mustShell(t, ctx, restored, "read restored RAM sentinel", "cat "+ckptRAMSentinelPath)
	if restoredRAM != ckptRAMSentinelValue {
		t.Fatalf("restored RAM sentinel = %q, want %q", restoredRAM, ckptRAMSentinelValue)
	}
	restoredDisk := mustShell(t, ctx, restored, "read restored disk sentinel", "cat "+ckptDiskSentinelPath)
	if restoredDisk != ckptDiskSentinelValue {
		t.Fatalf("restored disk sentinel = %q, want %q", restoredDisk, ckptDiskSentinelValue)
	}

	postRestoreTickBase := mustParseUint(
		t,
		strings.TrimSpace(mustShell(t, ctx, restored, "read post-restore tick baseline", "cat "+ckptTickFile)),
		"post-restore tick baseline",
	)
	if postRestoreTickBase < tickBeforeExport {
		t.Fatalf("expected post-restore tick >= %d, got %d", tickBeforeExport, postRestoreTickBase)
	}

	tickAdvanceScript := fmt.Sprintf(
		"i=0; while [ \"$i\" -lt 50 ]; do "+
			"tick=$(cat %s); "+
			"if [ \"$tick\" -gt %d ]; then "+
			"printf '%%s' \"$tick\"; exit 0; "+
			"fi; "+
			"i=$((i+1)); sleep 0.1; "+
			"done; "+
			"exit 1",
		ckptTickFile,
		postRestoreTickBase,
	)
	tickAfterRestore := mustParseUint(
		t,
		strings.TrimSpace(mustShell(t, ctx, restored, "wait for restored tick to advance", tickAdvanceScript)),
		"restored tick",
	)
	if tickAfterRestore <= postRestoreTickBase {
		t.Fatalf("expected restored tick > %d, got %d", postRestoreTickBase, tickAfterRestore)
	}

	// Verify bidirectional disk and RAM isolation between Box B and Box A.
	mustShell(
		t,
		ctx,
		restored,
		"write restored-only markers",
		fmt.Sprintf("printf 'restored-only' > %s && sync && printf 'restored-only' > %s", ckptRestoredDiskMark, ckptRestoredRAMMark),
	)
	sourceIsolation := mustShell(
		t,
		ctx,
		source,
		"verify restored-only markers absent on source",
		fmt.Sprintf("test ! -e %s && test ! -e %s && cat %s", ckptRestoredDiskMark, ckptRestoredRAMMark, ckptDiskSentinelPath),
	)
	if sourceIsolation != ckptDiskSentinelValue {
		t.Fatalf("source disk sentinel after isolation check = %q, want %q", sourceIsolation, ckptDiskSentinelValue)
	}

	mustShell(
		t,
		ctx,
		source,
		"write source-only markers",
		fmt.Sprintf("printf 'source-only' > %s && sync && printf 'source-only' > %s", ckptSourceDiskMark, ckptSourceRAMMark),
	)
	restoredIsolation := mustShell(
		t,
		ctx,
		restored,
		"verify source-only markers absent on restored",
		fmt.Sprintf("test ! -e %s && test ! -e %s && cat %s", ckptSourceDiskMark, ckptSourceRAMMark, ckptDiskSentinelPath),
	)
	if restoredIsolation != ckptDiskSentinelValue {
		t.Fatalf("restored disk sentinel after isolation check = %q, want %q", restoredIsolation, ckptDiskSentinelValue)
	}

	if err := restored.Stop(ctx); err != nil {
		t.Fatalf("Stop restored box: %v", err)
	}
	if err := source.Stop(ctx); err != nil {
		t.Fatalf("Stop source box: %v", err)
	}
	if err := fixture.runtime.Remove(ctx, fixture.restoredID); err != nil {
		t.Fatalf("Remove restored box: %v", err)
	}
	fixture.restoredID = ""
	if err := fixture.runtime.Remove(ctx, fixture.sourceID); err != nil {
		t.Fatalf("Remove source box: %v", err)
	}
	fixture.sourceID = ""
}

func requireFullCheckpointEnv(t *testing.T) string {
	t.Helper()

	if runtime.GOOS != "linux" || runtime.GOARCH != "amd64" {
		t.Skipf("full memory checkpoint requires linux/amd64, got %s/%s", runtime.GOOS, runtime.GOARCH)
	}
	kvmFile, err := os.OpenFile("/dev/kvm", os.O_RDWR, 0)
	if err != nil {
		t.Skipf("/dev/kvm is not read-write: %v", err)
	}
	_ = kvmFile.Close()

	kernelPath := strings.TrimSpace(os.Getenv("VMM_KERNEL"))
	if kernelPath == "" {
		t.Skipf("VMM_KERNEL is not set")
	}
	info, err := os.Stat(kernelPath)
	if err != nil || !info.Mode().IsRegular() {
		t.Skipf("VMM_KERNEL %q does not exist or is not a regular file: %v", kernelPath, err)
	}
	return kernelPath
}

func newFullCheckpointFixture(t *testing.T, ctx context.Context) *fullCheckpointFixture {
	t.Helper()

	opts := []boxlite.RuntimeOption{
		boxlite.WithHomeDir(t.TempDir()),
		boxlite.WithExperimentalFeatures("custom-kernel"),
	}
	if local := strings.TrimSpace(os.Getenv("BOXLITE_TEST_REGISTRY")); local != "" {
		opts = append(opts, boxlite.WithImageRegistries(boxlite.ImageRegistry{
			Host:      local,
			Transport: boxlite.RegistryTransportHTTP,
			Search:    true,
		}))
	}

	rt, err := boxlite.NewRuntime(opts...)
	if err != nil {
		t.Fatalf("NewRuntime: %v", err)
	}

	fixture := &fullCheckpointFixture{
		t:       t,
		ctx:     ctx,
		runtime: rt,
	}
	t.Cleanup(fixture.cleanup)
	return fixture
}

func (f *fullCheckpointFixture) cleanup() {
	cleanupCtx, cleanupCancel := context.WithTimeout(context.Background(), 2*time.Minute)
	defer cleanupCancel()

	if f.restoredID != "" {
		if err := f.runtime.ForceRemove(cleanupCtx, f.restoredID); err != nil {
			f.t.Errorf("ForceRemove restored box: %v", err)
		}
	}
	if f.sourceID != "" {
		if err := f.runtime.ForceRemove(cleanupCtx, f.sourceID); err != nil {
			f.t.Errorf("ForceRemove source box: %v", err)
		}
	}
	if f.restored != nil {
		if err := f.restored.Close(); err != nil {
			f.t.Errorf("Close restored box handle: %v", err)
		}
	}
	if f.source != nil {
		if err := f.source.Close(); err != nil {
			f.t.Errorf("Close source box handle: %v", err)
		}
	}
	if err := f.runtime.Close(); err != nil {
		f.t.Errorf("Close runtime: %v", err)
	}
}

func assertBoxState(t *testing.T, ctx context.Context, box *boxlite.Box, want boxlite.State, label string) {
	t.Helper()

	info, err := box.Info(ctx)
	if err != nil {
		t.Fatalf("Info(%s): %v", label, err)
	}
	if info.State != want {
		t.Fatalf("%s state = %q, want %q", label, info.State, want)
	}
}

func mustShell(t *testing.T, ctx context.Context, box *boxlite.Box, label, script string) string {
	t.Helper()

	res, err := box.Exec(ctx, "/bin/sh", "-c", script)
	if err != nil {
		t.Fatalf("%s: Exec failed: %v", label, err)
	}
	if res == nil {
		t.Fatalf("%s: Exec returned nil result", label)
	}
	if res.ExitCode != 0 {
		t.Fatalf("%s: exit code = %d, want 0; stdout=%q stderr=%q", label, res.ExitCode, res.Stdout, res.Stderr)
	}
	return res.Stdout
}

func workerLivenessScript(pid uint64) string {
	return fmt.Sprintf(
		"stat_line=$(cat /proc/%d/stat) && "+
			"state=${stat_line##*) } && "+
			"state=${state%%%% *} && "+
			"test -n \"$state\" && test \"$state\" != \"Z\" && "+
			"cmdline=$(tr '\\0' ' ' < /proc/%d/cmdline) && "+
			"case \"$cmdline\" in *%s*%s*) printf '%%s' \"$state\" ;; *) echo \"unexpected cmdline: $cmdline\"; exit 1 ;; esac",
		pid,
		pid,
		ckptPIDFile,
		ckptTickFile,
	)
}

func mustParseUint(t *testing.T, raw, label string) uint64 {
	t.Helper()

	v, err := strconv.ParseUint(raw, 10, 64)
	if err != nil {
		t.Fatalf("parse %s from %q: %v", label, raw, err)
	}
	return v
}
