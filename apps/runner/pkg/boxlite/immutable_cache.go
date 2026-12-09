package boxlite

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"log/slog"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/storage"
	"golang.org/x/sync/singleflight"
	"golang.org/x/sys/unix"
)

type cacheRuntime interface {
	CacheDownloadsDir() (string, error)
	LocalCacheMembers() ([]sdk.RunnerCacheMember, error)
	InspectLocal(scope, version string) (*sdk.RunnerCacheMember, error)
	PrepareCacheParent(id string, access sdk.RunnerCacheAccess) (*sdk.RunnerCacheMember, error)
	FinishCachePreparation(id string) error
	CanEvictLocal(sdk.RunnerCacheMember) (bool, error)
	EvictLocal(sdk.RunnerCacheMember, sdk.RunnerRecoveryRef) (sdk.RunnerEviction, error)
	RegisterLocal(sdk.RunnerCacheMember, sdk.RunnerRecoveryRef, string) error
}

type coldStore interface {
	protect(context.Context, sdk.RunnerCacheMember) (sdk.RunnerRecoveryRef, error)
	fetch(context.Context, sdk.RunnerCacheMember, string) error
}

type diskColdStore struct{ store storage.ColdStore }

func (g diskColdStore) protect(ctx context.Context, m sdk.RunnerCacheMember) (sdk.RunnerRecoveryRef, error) {
	ref := sdk.RunnerRecoveryRef{Scope: m.Scope, Digest: m.Digest}
	object := storage.ColdObject{SHA256: m.Digest}
	if strings.HasPrefix(m.Scope, "image:") {
		object.ImageScope = scopeHash(m.Scope)
	} else if m.Source != nil && m.Source.ArchiveSHA != nil {
		ref = *m.Source
		object.ObjectVersion = storage.ObjectVersion{URI: ref.URI, ID: ref.ObjectVersion}
		object.SHA256 = *ref.ArchiveSHA
	} else {
		return ref, fmt.Errorf("missing protected source for checkpoint member")
	}
	pinned, err := g.store.UploadCold(ctx, object, m.Path)
	if err != nil {
		return sdk.RunnerRecoveryRef{}, err
	}
	ref.URI, ref.ObjectVersion = pinned.URI, pinned.ID
	return ref, nil
}

func (g diskColdStore) fetch(ctx context.Context, m sdk.RunnerCacheMember, path string) error {
	r := m.Recovery
	o := storage.ColdObject{ObjectVersion: storage.ObjectVersion{URI: r.URI, ID: r.ObjectVersion}, SHA256: m.Digest}
	if r.ArchiveSHA != nil {
		o.SHA256 = *r.ArchiveSHA
	} else {
		o.ImageScope = scopeHash(m.Scope)
	}
	return g.store.DownloadCold(ctx, o, path)
}

func scopeHash(scope string) string {
	sum := sha256.Sum256([]byte(scope))
	return hex.EncodeToString(sum[:])
}
func memberKey(m sdk.RunnerCacheMember) string { return scopeHash(m.Scope) + "-" + m.Digest }

type cacheUse struct {
	gate     sync.RWMutex
	persist  sync.Mutex
	sequence atomic.Uint64
}

type immutableTier struct {
	ctx       context.Context
	runtime   cacheRuntime
	remote    coldStore
	root      string
	downloads string
	logger    *slog.Logger
	transfers singleflight.Group
	workers   sync.RWMutex
	mu        sync.Mutex
	clock     atomic.Uint64
	uses      map[string]*cacheUse
}

func openTier(ctx context.Context, rt cacheRuntime, remote coldStore, root string, logger *slog.Logger) (*immutableTier, error) {
	t := &immutableTier{ctx: ctx, runtime: rt, remote: remote, root: root, logger: logger, uses: make(map[string]*cacheUse)}
	downloads, err := rt.CacheDownloadsDir()
	if err != nil {
		return nil, err
	}
	t.downloads = downloads
	if err := reconcileDownloads(downloads); err != nil {
		return nil, err
	}
	dir := filepath.Join(root, "access")
	if err := os.MkdirAll(dir, 0700); err != nil {
		return nil, err
	}
	files, err := os.ReadDir(dir)
	if err != nil {
		return nil, err
	}
	for _, file := range files {
		key := file.Name()
		if strings.HasPrefix(key, ".") {
			continue
		}
		if len(key) != 129 || key[64] != '-' || !file.Type().IsRegular() {
			return nil, fmt.Errorf("invalid cache access record %q", key)
		}
		if _, err := hex.DecodeString(key[:64] + key[65:]); err != nil {
			return nil, err
		}
		raw, err := os.ReadFile(filepath.Join(dir, key))
		if err != nil {
			return nil, err
		}
		seq, err := strconv.ParseUint(string(raw), 10, 64)
		if err != nil {
			return nil, fmt.Errorf("read cache access record %s: %w", key, err)
		}
		use := &cacheUse{}
		use.sequence.Store(seq)
		t.uses[key] = use
		t.clock.Store(max(t.clock.Load(), seq))
	}
	return t, nil
}

func (t *immutableTier) entry(key string) *cacheUse {
	t.mu.Lock()
	defer t.mu.Unlock()
	if u := t.uses[key]; u != nil {
		return u
	}
	u := &cacheUse{}
	t.uses[key] = u
	return u
}

// An access record belongs to a physical member, so aliases and Boxes share one order.
func (t *immutableTier) touch(key string, use *cacheUse) error {
	use.persist.Lock()
	defer use.persist.Unlock()
	sequence := t.clock.Add(1)
	use.sequence.Store(sequence)
	dir := filepath.Join(t.root, "access")
	file, err := os.CreateTemp(dir, ".touch-")
	if err != nil {
		return err
	}
	defer os.Remove(file.Name())
	_, err = file.WriteString(strconv.FormatUint(sequence, 10))
	if err == nil {
		err = file.Sync()
	}
	if err = errors.Join(err, file.Close()); err != nil {
		return err
	}
	if err = os.Rename(file.Name(), filepath.Join(dir, key)); err != nil {
		return err
	}
	d, err := os.Open(dir)
	if err != nil {
		return err
	}
	return errors.Join(d.Sync(), d.Close())
}

func (c *Client) recordCacheParent(id string) {
	if c.cacheTier == nil {
		return
	}
	t := c.cacheTier
	member, err := t.runtime.PrepareCacheParent(id, sdk.CacheBound)
	if err == nil && member != nil {
		key := memberKey(*member)
		u := t.entry(key)
		u.gate.RLock()
		err = t.touch(key, u)
		u.gate.RUnlock()
	}
	if err != nil {
		t.logger.Warn("Could not record immutable disk access", "box", id, "error", err)
	}
}

// beginCacheAccess holds the local parent through the native operation. Its caller
// reports success after opening the disk, so failed operations never move the LRU.
func (c *Client) beginCacheAccess(ctx context.Context, id string, access sdk.RunnerCacheAccess) (func(bool), error) {
	t := c.cacheTier
	if t == nil {
		return func(bool) {}, nil
	}
	recordBound := func(success bool) {
		if success {
			c.recordCacheParent(id)
		}
	}
	if t.remote == nil {
		return recordBound, nil
	}
	finish := func() {
		if err := t.runtime.FinishCachePreparation(id); err != nil {
			t.logger.Warn("Could not release cache preparation", "error", err)
		}
	}
	member, err := t.runtime.PrepareCacheParent(id, access)
	if err != nil {
		finish()
		return nil, err
	}
	if member == nil {
		return func(success bool) { defer finish(); recordBound(success) }, nil
	}
	key := memberKey(*member)
	u := t.entry(key)
	u.gate.RLock()
	release := func() { u.gate.RUnlock(); finish() }
	latest, err := t.runtime.InspectLocal(member.Scope, member.Version)
	if err == nil {
		switch {
		case latest == nil || latest.Digest != member.Digest:
			err = fmt.Errorf("immutable member changed during preparation")
		case !latest.Resident():
			err = t.restore(ctx, *latest)
		}
	}
	if err != nil {
		release()
		return nil, err
	}
	return func(success bool) {
		defer release()
		if success {
			if err := t.touch(key, u); err != nil {
				t.logger.Warn("Could not persist immutable disk access", "error", err)
			}
		}
	}, nil
}

func (c *Client) withCacheParent(ctx context.Context, id string, access sdk.RunnerCacheAccess, operation func() error) error {
	finish, err := c.beginCacheAccess(ctx, id, access)
	if err != nil {
		return err
	}
	success := false
	defer func() { finish(success) }()
	err = operation()
	success = err == nil
	return err
}

// WithGuestDisk protects a disk only when an SDK guest operation could boot the Box.
func (c *Client) WithGuestDisk(ctx context.Context, boxID string, bx *sdk.Box, operation func() error) error {
	if c.cacheTier == nil {
		return operation()
	}
	info, err := bx.Info(ctx)
	if err != nil {
		return err
	}
	if info.State != sdk.StateConfigured && info.State != sdk.StateStopped {
		return operation()
	}
	admission, err := c.lockCheckpointTarget(ctx, boxID)
	if err != nil {
		return err
	}
	defer admission.Close()
	return c.withCacheParent(ctx, bx.ID(), sdk.CacheGuest, operation)
}

func guestResult[T any](ctx context.Context, c *Client, id string, bx *sdk.Box, operation func() (T, error)) (T, error) {
	var value T
	err := c.WithGuestDisk(ctx, id, bx, func() error {
		var err error
		value, err = operation()
		return err
	})
	return value, err
}

func (t *immutableTier) restore(ctx context.Context, m sdk.RunnerCacheMember) error {
	if m.Recovery == nil || t.remote == nil {
		return fmt.Errorf("immutable member %s has no available cold replica", m.Digest)
	}
	ch := t.transfers.DoChan(memberKey(m), func() (any, error) {
		t.workers.RLock()
		defer t.workers.RUnlock()
		if err := t.ctx.Err(); err != nil {
			return nil, err
		}
		latest, err := t.runtime.InspectLocal(m.Scope, m.Version)
		if err != nil {
			return nil, err
		}
		if latest == nil || latest.Digest != m.Digest {
			return nil, fmt.Errorf("immutable member changed before download")
		}
		if latest.Resident() {
			return nil, nil
		}
		if latest.Recovery == nil {
			return nil, fmt.Errorf("missing cold recovery reference")
		}
		path, cleanup, err := newDownloadStage(t.downloads)
		if err != nil {
			return nil, err
		}
		defer cleanup()
		transfer, cancel := context.WithTimeout(t.ctx, 30*time.Minute)
		defer cancel()
		if err = t.remote.fetch(transfer, *latest, path); err != nil {
			return nil, err
		}
		return nil, t.runtime.RegisterLocal(*latest, *latest.Recovery, path)
	})
	select {
	case result := <-ch:
		return result.Err
	case <-ctx.Done():
		return ctx.Err()
	}
}

func diskUsage(path string) (uint8, error) {
	var info unix.Statfs_t
	if err := unix.Statfs(path, &info); err != nil {
		return 0, err
	}
	if info.Blocks == 0 {
		return 0, fmt.Errorf("cannot measure cache filesystem")
	}
	return uint8(100 * (uint64(info.Blocks) - uint64(info.Bavail)) / uint64(info.Blocks)), nil
}

func (t *immutableTier) sweep(ctx context.Context, high, low uint8, usage func() (uint8, error)) (uint64, error) {
	used, err := usage()
	if err != nil || used < high {
		return 0, err
	}
	members, err := t.runtime.LocalCacheMembers()
	if err != nil {
		return 0, err
	}
	type observed struct {
		m   sdk.RunnerCacheMember
		use *cacheUse
		seq uint64
	}
	candidates := make([]observed, 0, len(members))
	for _, m := range members {
		u := t.entry(memberKey(m))
		candidates = append(candidates, observed{m, u, u.sequence.Load()})
	}
	sort.SliceStable(candidates, func(i, j int) bool { return candidates[i].seq < candidates[j].seq })
	var released uint64
	var images, checkpoints struct{ protected, released uint64 }
	seen := make(map[[2]uint64]bool)
	defer func() {
		t.logger.Info("Immutable cache sweep",
			"image_protected_bytes", images.protected, "image_released_bytes", images.released,
			"checkpoint_protected_bytes", checkpoints.protected, "checkpoint_released_bytes", checkpoints.released)
	}()
	var failures error
	for _, item := range candidates {
		if err = ctx.Err(); err != nil {
			return released, err
		}
		used, err = usage()
		if err != nil {
			return released, err
		}
		if used <= low {
			break
		}
		stamp := item.m.Stamp
		if stamp == nil {
			continue
		}
		inode := [2]uint64{stamp.Device, stamp.Inode}
		if seen[inode] {
			continue
		}
		seen[inode] = true
		account := &images
		if strings.HasPrefix(item.m.Scope, "checkpoint:") {
			account = &checkpoints
		}
		account.protected += item.m.AllocatedBytes
		if item.use.sequence.Load() != item.seq {
			continue
		}
		okay, err := t.runtime.CanEvictLocal(item.m)
		if err != nil {
			failures = errors.Join(failures, err)
			continue
		}
		if !okay {
			continue
		}
		transfer, cancel := context.WithTimeout(ctx, 30*time.Minute)
		recovery, err := t.remote.protect(transfer, item.m)
		cancel()
		if err != nil {
			failures = errors.Join(failures, err)
			continue
		}
		// A use that finished during remote protection still invalidates this candidate.
		if !item.use.gate.TryLock() {
			continue
		}
		if item.use.sequence.Load() == item.seq {
			result, evictErr := t.runtime.EvictLocal(item.m, recovery)
			failures = errors.Join(failures, evictErr)
			if evictErr == nil {
				switch result.Status {
				case "evicted":
					account.protected -= item.m.AllocatedBytes
					account.released += result.ReleasedBytes
					released += result.ReleasedBytes
				case "already_absent":
					account.protected -= item.m.AllocatedBytes
				}
			}
		}
		item.use.gate.Unlock()
	}
	used, err = usage()
	if err != nil {
		return released, errors.Join(failures, err)
	}
	if used > low {
		t.logger.Warn("Insufficient reclaimable immutable disk space", "usedPercent", used, "lowPercent", low, "releasedBytes", released)
	}
	return released, failures
}

func (c *Client) StartCacheTier(ctx context.Context, store storage.ColdStore, high, low uint8) (func(), error) {
	var remote coldStore
	if store != nil {
		if low == 0 || low >= high || high > 100 {
			return nil, fmt.Errorf("immutable cache needs 0 < low < high <= 100 watermarks")
		}
		remote = diskColdStore{store: store}
	}
	worker, cancel := context.WithCancel(ctx)
	tier, err := openTier(worker, c.runtime, remote, filepath.Join(c.homeDir, "work", "immutable-cache"), c.logger)
	if err != nil {
		cancel()
		return nil, err
	}
	c.cacheTier = tier
	if remote == nil {
		return cancel, nil
	}
	stopped := make(chan struct{})
	go func() {
		defer close(stopped)
		timer := time.NewTicker(time.Minute)
		defer timer.Stop()
		for {
			released, err := tier.sweep(worker, high, low, func() (uint8, error) { return diskUsage(tier.root) })
			if err != nil && worker.Err() == nil {
				c.logger.Warn("Immutable cache sweep failed", "error", err)
			}
			if released != 0 {
				c.logger.Info("Reclaimed immutable cache", "allocatedBytes", released)
			}
			select {
			case <-worker.Done():
				return
			case <-timer.C:
			}
		}
	}()
	return func() { cancel(); <-stopped; tier.workers.Lock(); tier.workers.Unlock() }, nil
}
