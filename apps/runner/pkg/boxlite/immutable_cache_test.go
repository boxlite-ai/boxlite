package boxlite

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"testing"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
)

type testColdStore struct {
	onProtect func(context.Context, sdk.RunnerCacheMember) (sdk.RunnerRecoveryRef, error)
	onFetch   func(context.Context, sdk.RunnerCacheMember, string) error
}

func (s testColdStore) protect(ctx context.Context, m sdk.RunnerCacheMember) (sdk.RunnerRecoveryRef, error) {
	return s.onProtect(ctx, m)
}
func (s testColdStore) fetch(ctx context.Context, m sdk.RunnerCacheMember, path string) error {
	return s.onFetch(ctx, m, path)
}

// The fake records the operations that cross the local-runtime boundary. File residency is real.
type tierRuntime struct {
	members map[string]sdk.RunnerCacheMember
	evicted []string
}

func (f *tierRuntime) CacheDownloadsDir() (string, error) {
	return filepath.Join(filepath.Dir(f.members["image"].Path), ".downloads"), nil
}
func (f *tierRuntime) InspectLocal(scope, version string) (*sdk.RunnerCacheMember, error) {
	m := f.members[version]
	if m.Scope != scope {
		return nil, nil
	}
	if stat, err := os.Stat(m.Path); err == nil {
		file := stat.Sys().(*syscall.Stat_t)
		m.Stamp = &sdk.RunnerFileStamp{Device: uint64(file.Dev), Inode: file.Ino}
		m.AllocatedBytes = uint64(file.Blocks) * 512
	} else if !errors.Is(err, os.ErrNotExist) {
		return nil, err
	} else {
		m.Stamp = nil
	}
	return &m, nil
}
func (f *tierRuntime) PrepareCacheParent(id string, _ sdk.RunnerCacheAccess) (*sdk.RunnerCacheMember, error) {
	m := f.members[id]
	return f.InspectLocal(m.Scope, m.Version)
}
func (f *tierRuntime) FinishCachePreparation(string) error { return nil }
func (f *tierRuntime) LocalCacheMembers() ([]sdk.RunnerCacheMember, error) {
	out := []sdk.RunnerCacheMember{}
	for id := range f.members {
		m, err := f.PrepareCacheParent(id, sdk.CacheBound)
		if err != nil {
			return nil, err
		}
		if m.Resident() {
			out = append(out, *m)
		}
	}
	return out, nil
}
func (f *tierRuntime) CanEvictLocal(sdk.RunnerCacheMember) (bool, error) { return true, nil }
func (f *tierRuntime) EvictLocal(m sdk.RunnerCacheMember, _ sdk.RunnerRecoveryRef) (sdk.RunnerEviction, error) {
	if err := os.Remove(m.Path); err != nil {
		return sdk.RunnerEviction{}, err
	}
	f.evicted = append(f.evicted, m.Version)
	return sdk.RunnerEviction{Status: "evicted", ReleasedBytes: 4096}, nil
}
func (f *tierRuntime) RegisterLocal(m sdk.RunnerCacheMember, _ sdk.RunnerRecoveryRef, path string) error {
	contents, err := os.ReadFile(path)
	if err != nil {
		return err
	}
	return os.WriteFile(m.Path, contents, 0600)
}

func makeTierRuntime(t *testing.T) *tierRuntime {
	t.Helper()
	rt := &tierRuntime{members: map[string]sdk.RunnerCacheMember{}}
	dir := t.TempDir()
	for _, v := range []string{"image", "checkpoint"} {
		path := filepath.Join(dir, v)
		if err := os.WriteFile(path, []byte(v), 0600); err != nil {
			t.Fatal(err)
		}
		rt.members[v] = sdk.RunnerCacheMember{Scope: v + ":source", Version: v, Digest: scopeHash(v), Path: path,
			Recovery: &sdk.RunnerRecoveryRef{URI: "gs://test/" + v, ObjectVersion: "1"}, Size: uint64(len(v))}
	}
	return rt
}

func TestImmutableTierOrdersDiskAccessAcrossRestart(t *testing.T) {
	rt := makeTierRuntime(t)
	root := t.TempDir()
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	remote := testColdStore{onProtect: func(_ context.Context, m sdk.RunnerCacheMember) (sdk.RunnerRecoveryRef, error) {
		return *m.Recovery, nil
	}}
	// A Runner without GCS still records accesses for the next configured sweep.
	tier, err := openTier(t.Context(), rt, nil, root, logger)
	if err != nil {
		t.Fatal(err)
	}
	client := Client{cacheTier: tier}
	for _, id := range []string{"image", "checkpoint", "image"} {
		if err = client.withCacheParent(t.Context(), id, sdk.CacheBound, func() error { return nil }); err != nil {
			t.Fatal(err)
		}
	}
	reopened, err := openTier(t.Context(), rt, remote, root, logger)
	if err != nil {
		t.Fatal(err)
	}
	usage := func() (uint8, error) {
		if len(rt.evicted) > 0 {
			return 75, nil
		}
		return 95, nil
	}
	released, err := reopened.sweep(t.Context(), 90, 80, usage)
	if err != nil || released != 4096 || len(rt.evicted) != 1 || rt.evicted[0] != "checkpoint" {
		t.Fatalf("evicted=%v bytes=%d err=%v", rt.evicted, released, err)
	}
}

func TestImmutableTierRejectsCandidateUsedDuringProtection(t *testing.T) {
	rt := makeTierRuntime(t)
	delete(rt.members, "checkpoint")
	started := make(chan struct{})
	proceed := make(chan struct{})
	remote := testColdStore{onProtect: func(_ context.Context, m sdk.RunnerCacheMember) (sdk.RunnerRecoveryRef, error) {
		close(started)
		<-proceed
		return *m.Recovery, nil
	}}
	tier, err := openTier(t.Context(), rt, remote, t.TempDir(), slog.Default())
	if err != nil {
		t.Fatal(err)
	}
	done := make(chan error, 1)
	go func() {
		_, err := tier.sweep(t.Context(), 90, 80, func() (uint8, error) { return 95, nil })
		done <- err
	}()
	<-started
	client := Client{cacheTier: tier}
	if err = client.withCacheParent(t.Context(), "image", sdk.CacheBound, func() error { return nil }); err != nil {
		t.Fatal(err)
	}
	close(proceed)
	if err = <-done; err != nil || len(rt.evicted) != 0 {
		t.Fatalf("recently used candidate evicted: %v %v", rt.evicted, err)
	}
}

func TestImmutableTierCoalescesColdReadersAfterFirstCancels(t *testing.T) {
	rt := makeTierRuntime(t)
	m := rt.members["image"]
	if err := os.Remove(m.Path); err != nil {
		t.Fatal(err)
	}
	started := make(chan struct{})
	allow := make(chan struct{})
	var reads atomic.Int32
	remote := testColdStore{onFetch: func(ctx context.Context, _ sdk.RunnerCacheMember, path string) error {
		if reads.Add(1) == 1 {
			close(started)
		}
		select {
		case <-allow:
		case <-ctx.Done():
			return ctx.Err()
		}
		return os.WriteFile(path, []byte("image"), 0600)
	}}
	tier, err := openTier(t.Context(), rt, remote, t.TempDir(), slog.Default())
	if err != nil {
		t.Fatal(err)
	}
	client := Client{cacheTier: tier}
	check := func() error {
		data, err := os.ReadFile(m.Path)
		if err == nil && string(data) != "image" {
			return errors.New("wrong disk")
		}
		return err
	}
	first, cancel := context.WithCancel(t.Context())
	defer cancel()
	out := make(chan error, 1)
	go func() { out <- client.withCacheParent(first, "image", sdk.CacheBound, check) }()
	<-started
	var wait sync.WaitGroup
	failures := make(chan error, 2)
	for i := 0; i < 2; i++ {
		wait.Add(1)
		go func() {
			defer wait.Done()
			failures <- client.withCacheParent(t.Context(), "image", sdk.CacheBound, check)
		}()
	}
	cancel()
	if err = <-out; !errors.Is(err, context.Canceled) {
		t.Fatalf("first reader: %v", err)
	}
	close(allow)
	wait.Wait()
	close(failures)
	for err = range failures {
		if err != nil {
			t.Fatal(err)
		}
	}
	if reads.Load() != 1 {
		t.Fatalf("%d downloads for one member", reads.Load())
	}
}

func TestImmutableTierGuestOperationReopensOnlyOnWake(t *testing.T) {
	for _, state := range []string{"stopped", "running"} {
		t.Run(state, func(t *testing.T) {
			client := checkpointRESTClient(t, func(w http.ResponseWriter, r *http.Request) {
				w.Header().Set("Content-Type", "application/json")
				_, _ = io.WriteString(w, checkpointWireBox("image", "guest", state, "alpine"))
			})
			rt := makeTierRuntime(t)
			member := rt.members["image"]
			if err := os.Remove(member.Path); err != nil {
				t.Fatal(err)
			}
			count := 0
			remote := testColdStore{onFetch: func(_ context.Context, _ sdk.RunnerCacheMember, path string) error {
				count++
				return os.WriteFile(path, []byte("image"), 0600)
			}}
			var err error
			client.cacheTier, err = openTier(t.Context(), rt, remote, t.TempDir(), slog.Default())
			if err != nil {
				t.Fatal(err)
			}
			box, err := client.GetBox(t.Context(), "guest")
			if err != nil {
				t.Fatal(err)
			}
			err = client.WithGuestDisk(t.Context(), "guest", box, func() error {
				if state == "running" {
					return nil
				}
				_, err := os.ReadFile(member.Path)
				return err
			})
			if err != nil || (count == 1) != (state == "stopped") {
				t.Fatalf("guest operation in %s: downloads=%d, err=%v", state, count, err)
			}
		})
	}
}

func TestImmutableTierAccountsForSharedInodeOnceWhenProtectionFails(t *testing.T) {
	rt := makeTierRuntime(t)
	image := rt.members["image"]
	alias := image
	alias.Version = "alias"
	rt.members[alias.Version] = alias
	remote := testColdStore{onProtect: func(_ context.Context, m sdk.RunnerCacheMember) (sdk.RunnerRecoveryRef, error) {
		if m.Scope == image.Scope {
			return sdk.RunnerRecoveryRef{}, errors.New("hold failed")
		}
		return *m.Recovery, nil
	}}
	var report bytes.Buffer
	tier, err := openTier(t.Context(), rt, remote, t.TempDir(), slog.New(slog.NewJSONHandler(&report, nil)))
	if err != nil {
		t.Fatal(err)
	}
	if _, err := tier.sweep(t.Context(), 90, 80, func() (uint8, error) { return 95, nil }); err == nil {
		t.Fatal("unprotected upload reported success")
	}
	m, err := rt.InspectLocal(image.Scope, image.Version)
	if err != nil {
		t.Fatal(err)
	}
	for _, field := range []string{
		fmt.Sprintf(`"image_protected_bytes":%d`, m.AllocatedBytes),
		`"image_released_bytes":0`, `"checkpoint_protected_bytes":0`, `"checkpoint_released_bytes":4096`,
	} {
		if !strings.Contains(report.String(), field) {
			t.Fatalf("missing %s in %s", field, report.String())
		}
	}
}

func TestImmutableTierRestartReclaimsOnlyAbandonedDownloads(t *testing.T) {
	rt := makeTierRuntime(t)
	root := t.TempDir()
	reopen := func() *immutableTier {
		tier, err := openTier(t.Context(), rt, nil, root, slog.Default())
		if err != nil {
			t.Fatal(err)
		}
		return tier
	}
	tier := reopen()
	path, done, err := newDownloadStage(tier.downloads)
	if err != nil {
		t.Fatal(err)
	}
	defer done()
	if err := os.WriteFile(path, []byte("live transfer"), 0600); err != nil {
		t.Fatal(err)
	}
	// An interrupted worker leaves a partial archive or extracted disk and no kernel lock.
	orphan, err := os.MkdirTemp(tier.downloads, "stage-")
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(orphan, "payload"), []byte("partial"), 0600); err != nil {
		t.Fatal(err)
	}
	reopen()
	if _, err := os.Stat(orphan); !os.IsNotExist(err) {
		t.Fatalf("abandoned stage still present: %v", err)
	}
	if data, err := os.ReadFile(path); err != nil || string(data) != "live transfer" {
		t.Fatalf("active stage: %q %v", data, err)
	}
}
