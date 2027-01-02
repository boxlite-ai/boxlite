// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"context"
	"errors"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"sync"
	"testing"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
)

// RecoverVolumeMounts runs before anything can dispatch a Box, so a record
// naming no local Box is provably stale: keeping it would wedge the instance's
// reclaim forever, because the steady state cannot tell it from a live
// reference. These cases pin the prune rule and its refusals on unknown state.
//
// The prune is only ever safe as a startup pass — mid-flight, a record can
// belong to a create that has not reached the runtime yet, which is exactly
// why Destroy deletes its own record instead of consulting liveness.
func TestRecoverVolumeMounts(t *testing.T) {
	ctx := context.Background()

	recoveringClient := func(t *testing.T, live map[string]bool, listErr error) *Client {
		t.Helper()
		base := t.TempDir()
		useVolumeMountBasePath(t, base)
		c := filestoreTestClient(t)
		c.testLocalBoxes = func(context.Context) (map[string]bool, error) {
			return live, listErr
		}
		return c
	}

	// restRecoveringClient answers the runtime listing through a REST runtime,
	// the same listing the production path consults, without a native runtime.
	restRecoveringClient := func(t *testing.T, handler http.HandlerFunc) *Client {
		t.Helper()
		base := t.TempDir()
		useVolumeMountBasePath(t, base)
		server := httptest.NewServer(handler)
		t.Cleanup(server.Close)
		rt, err := sdk.NewRest(sdk.BoxliteRestOptions{URL: server.URL})
		if err != nil {
			t.Fatalf("NewRest failed: %v", err)
		}
		t.Cleanup(func() { rt.Close() })
		return quietClient(t, rt, t.TempDir())
	}

	serveBoxes := func(body string) http.HandlerFunc {
		return func(w http.ResponseWriter, r *http.Request) {
			if r.Method != http.MethodGet || r.URL.Path != "/v1/boxes" {
				t.Errorf("unexpected listing request: %s %s", r.Method, r.URL.Path)
				w.WriteHeader(http.StatusNotFound)
				return
			}
			w.Header().Set("Content-Type", "application/json")
			_, _ = io.WriteString(w, body)
		}
	}

	staleMountFixture := func(t *testing.T, c *Client, boxID string) string {
		t.Helper()
		root := filepath.Join(getVolumeMountBasePath(), filestoreMountPrefix+"ml")
		if err := c.recordBoxVolumeMounts(ctx, boxID, []volumeMount{
			{hostPath: filestoreDataDir(root, "vol"), mountPath: "/nfs", rootPath: root, backend: volumeBackendFilestore, filestoreInstance: "ml"},
		}); err != nil {
			t.Fatalf("recordBoxVolumeMounts failed: %v", err)
		}
		volumeTestDir(t, root)
		return root
	}

	recordPath := func(boxID string) string {
		return filepath.Join(getVolumeMountRecordDir(), boxID+".json")
	}

	t.Run("a stale record is pruned and its orphaned mount reclaimed", func(t *testing.T) {
		probeLogPath := installFakeMountpoint(t, 1 /* not mounted */)
		c := recoveringClient(t, nil, nil)
		root := staleMountFixture(t, c, "gone")

		// A record write's leftover temp sibling: the prune counts only .json
		// records, and the cleanup's scanner skips non-json entries too.
		volumeTestFile(t, filepath.Join(getVolumeMountRecordDir(), "gone.json.retry.tmp"), "{}")

		c.RecoverVolumeMounts(ctx)

		if _, err := os.Stat(recordPath("gone")); !os.IsNotExist(err) {
			t.Errorf("the stale record survived recovery (stat err: %v)", err)
		}
		if _, err := os.Stat(root); !os.IsNotExist(err) {
			t.Errorf("the orphaned filestore root %s was not reclaimed (stat err: %v)", root, err)
		}
		if _, err := os.Stat(filepath.Join(getVolumeMountRecordDir(), "gone.json.retry.tmp")); err != nil {
			t.Errorf("the non-json sibling must be left for its writer: %v", err)
		}
		if got, want := commandLog(t, probeLogPath), []string{root}; !reflect.DeepEqual(got, want) {
			t.Errorf("probe log = %v, want exactly [%s]; the reclaim must reach the probe on the freed root", got, want)
		}
	})

	t.Run("a live box keeps its record and its mount", func(t *testing.T) {
		probeLogPath := installFakeMountpoint(t, 1 /* not mounted */)
		c := recoveringClient(t, map[string]bool{"live": true}, nil)
		root := staleMountFixture(t, c, "live")

		c.RecoverVolumeMounts(ctx)

		if _, err := os.Stat(recordPath("live")); err != nil {
			t.Errorf("the live box's record did not survive recovery: %v", err)
		}
		if _, err := os.Stat(root); err != nil {
			t.Errorf("the referenced filestore root %s did not survive recovery: %v", root, err)
		}
		if got := commandLog(t, probeLogPath); got != nil {
			t.Errorf("probe log = %v; a referenced root must not be probed at all", got)
		}
	})

	t.Run("a box directory counts as live even when the listing omits it", func(t *testing.T) {
		probeLogPath := installFakeMountpoint(t, 1 /* not mounted */)
		c := recoveringClient(t, map[string]bool{}, nil)
		root := staleMountFixture(t, c, "dironly")
		if err := os.MkdirAll(filepath.Join(c.homeDir, "boxes", "dironly"), 0755); err != nil {
			t.Fatal(err)
		}

		c.RecoverVolumeMounts(ctx)

		if _, err := os.Stat(recordPath("dironly")); err != nil {
			t.Errorf("the on-disk box's record did not survive recovery: %v", err)
		}
		if _, err := os.Stat(root); err != nil {
			t.Errorf("the root the surviving record references must not be reclaimed: %v", err)
		}
		if got := commandLog(t, probeLogPath); got != nil {
			t.Errorf("probe log = %v; a record backed by a box directory must not be pruned or reclaimed", got)
		}
	})

	t.Run("an unreadable checkpoint journal preserves references", func(t *testing.T) {
		installFakeMountpoint(t, 1)
		c := recoveringClient(t, map[string]bool{}, nil)
		root := staleMountFixture(t, c, "published")
		volumeTestDir(t, c.checkpointOperations().Root)
		volumeTestFile(t, filepath.Join(c.checkpointOperations().Root, "broken.json"), "{")

		c.RecoverVolumeMounts(ctx)

		for _, path := range []string{recordPath("published"), root} {
			if _, err := os.Stat(path); err != nil {
				t.Errorf("lost %s with unknown checkpoint ownership: %v", path, err)
			}
		}
	})

	t.Run("unknown local boxes prune nothing but cleanup still runs", func(t *testing.T) {
		probeLogPath := installFakeMountpoint(t, 1 /* not mounted */)
		c := recoveringClient(t, nil, errors.New("runtime unavailable"))
		root := staleMountFixture(t, c, "gone")

		// An unreferenced object-storage directory: its removal proves the
		// recovery's cleanup decided rather than aborting after the refused
		// prune.
		orphan := filepath.Join(getVolumeMountBasePath(), volumeMountPrefix+"orphan")
		volumeTestDir(t, orphan)

		c.RecoverVolumeMounts(ctx)

		if _, err := os.Stat(recordPath("gone")); err != nil {
			t.Errorf("the record must survive a refused prune (stat err: %v)", err)
		}
		if _, err := os.Stat(root); err != nil {
			t.Errorf("the root a refused-prune record still references must survive: %v", err)
		}
		if _, err := os.Stat(orphan); !os.IsNotExist(err) {
			t.Errorf("the orphaned object-storage directory %s was not reclaimed (stat err: %v)", orphan, err)
		}
		if got, want := commandLog(t, probeLogPath), []string{orphan}; !reflect.DeepEqual(got, want) {
			t.Errorf("probe log = %v, want exactly [%s]; the referenced root must not be probed", got, want)
		}
	})

	t.Run("an unwritable record directory prunes nothing", func(t *testing.T) {
		if os.Geteuid() == 0 {
			t.Skip("root can remove records from a read-only directory")
		}
		c := recoveringClient(t, nil, nil)
		root := staleMountFixture(t, c, "stuck")
		if err := os.Chmod(getVolumeMountRecordDir(), 0555); err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { os.Chmod(getVolumeMountRecordDir(), 0755) })

		c.RecoverVolumeMounts(ctx)

		if _, err := os.Stat(recordPath("stuck")); err != nil {
			t.Errorf("the unremovable record must survive the failed prune (stat err: %v)", err)
		}
		if _, err := os.Stat(root); err != nil {
			t.Errorf("the root the surviving record references must not be reclaimed: %v", err)
		}
	})

	t.Run("an unreadable record directory refuses the whole prune", func(t *testing.T) {
		if os.Geteuid() == 0 {
			t.Skip("root can list directories without read permission")
		}
		c := recoveringClient(t, nil, nil)
		root := staleMountFixture(t, c, "hidden")
		if err := os.Chmod(getVolumeMountRecordDir(), 0000); err != nil {
			t.Fatal(err)
		}

		c.RecoverVolumeMounts(ctx)

		// Restore access before asserting through the directory: a stat into a
		// 0000 directory fails for the traversal, not for a missing record.
		if err := os.Chmod(getVolumeMountRecordDir(), 0755); err != nil {
			t.Fatal(err)
		}
		if _, err := os.Stat(recordPath("hidden")); err != nil {
			t.Errorf("the record behind an unreadable directory must survive (stat err: %v)", err)
		}
		if _, err := os.Stat(root); err != nil {
			t.Errorf("the root behind an unreadable record directory must survive: %v", err)
		}
	})

	t.Run("an unreadable boxes directory refuses the prune", func(t *testing.T) {
		if os.Geteuid() == 0 {
			t.Skip("root can list directories without read permission")
		}
		c := recoveringClient(t, map[string]bool{"live": true}, nil)
		root := staleMountFixture(t, c, "boxed")
		if err := os.MkdirAll(filepath.Join(c.homeDir, "boxes"), 0755); err != nil {
			t.Fatal(err)
		}
		if err := os.Chmod(filepath.Join(c.homeDir, "boxes"), 0000); err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { os.Chmod(filepath.Join(c.homeDir, "boxes"), 0755) })

		c.RecoverVolumeMounts(ctx)

		if _, err := os.Stat(recordPath("boxed")); err != nil {
			t.Errorf("the record must survive when liveness cannot be established (stat err: %v)", err)
		}
		if _, err := os.Stat(root); err != nil {
			t.Errorf("the root must survive a refused prune: %v", err)
		}
	})

	t.Run("the runtime listing answers the liveness check", func(t *testing.T) {
		probeLogPath := installFakeMountpoint(t, 1 /* not mounted */)
		c := restRecoveringClient(t, serveBoxes(`{"boxes":[]}`))
		root := staleMountFixture(t, c, "ghost")

		c.RecoverVolumeMounts(ctx)

		if _, err := os.Stat(recordPath("ghost")); !os.IsNotExist(err) {
			t.Errorf("the record of a box the runtime does not know survived recovery (stat err: %v)", err)
		}
		if _, err := os.Stat(root); !os.IsNotExist(err) {
			t.Errorf("the orphaned root %s was not reclaimed after the listing-based prune (stat err: %v)", root, err)
		}
		if got := commandLog(t, probeLogPath); len(got) != 1 {
			t.Errorf("probe log = %v; the freed root must be probed exactly once", got)
		}
	})

	t.Run("a box only the runtime listing knows keeps its record", func(t *testing.T) {
		probeLogPath := installFakeMountpoint(t, 1 /* not mounted */)
		c := restRecoveringClient(t, serveBoxes(
			`{"boxes":[{"box_id":"listed","name":"listed","status":"stopped","created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z","image":"alpine:latest","cpus":1,"memory_mib":512}]}`))
		root := staleMountFixture(t, c, "listed")

		c.RecoverVolumeMounts(ctx)

		if _, err := os.Stat(recordPath("listed")); err != nil {
			t.Errorf("the record of a box the runtime listed did not survive recovery: %v", err)
		}
		if _, err := os.Stat(root); err != nil {
			t.Errorf("the referenced root must survive: %v", err)
		}
		if got := commandLog(t, probeLogPath); got != nil {
			t.Errorf("probe log = %v; a referenced root must not be probed", got)
		}
	})

	t.Run("a failing runtime listing refuses the prune", func(t *testing.T) {
		c := restRecoveringClient(t, func(w http.ResponseWriter, r *http.Request) {
			w.Header().Set("Content-Type", "application/json")
			w.WriteHeader(http.StatusInternalServerError)
			_, _ = io.WriteString(w, `{"error":{"code":"internal","message":"boom"}}`)
		})
		root := staleMountFixture(t, c, "gone")

		c.RecoverVolumeMounts(ctx)

		if _, err := os.Stat(recordPath("gone")); err != nil {
			t.Errorf("the record must survive a refused listing (stat err: %v)", err)
		}
		if _, err := os.Stat(root); err != nil {
			t.Errorf("the root must survive a refused prune: %v", err)
		}
	})
}

// quietClient builds a Client over the given runtime whose logger discards
// output; only the recovery paths under test touch it.
func quietClient(t *testing.T, rt *sdk.Runtime, home string) *Client {
	t.Helper()
	return &Client{
		runtime:       rt,
		homeDir:       home,
		volumeMutexes: make(map[string]*sync.Mutex),
		logger:        slog.New(slog.NewTextHandler(io.Discard, nil)),
	}
}

// The runtime listing contributes both IDs and stored names.
func TestLiveBoxIDSet(t *testing.T) {
	live := liveBoxIDSet([]sdk.BoxInfo{
		{ID: "id-a", Name: "name-a"},
		{ID: "id-b", Name: "id-b"},
	})

	want := map[string]bool{"id-a": true, "name-a": true, "id-b": true}
	if !reflect.DeepEqual(live, want) {
		t.Errorf("liveBoxIDSet = %v, want %v", live, want)
	}
	if empty := liveBoxIDSet(nil); empty == nil || len(empty) != 0 {
		t.Errorf("liveBoxIDSet(nil) must return an empty set")
	}
}

// A client without a home dir cannot consult the box directories; the runtime
// listing alone decides.
func TestLocalVolumeBoxIDsWithoutHomeDir(t *testing.T) {
	c := testClient(t)
	c.testLocalBoxes = func(context.Context) (map[string]bool, error) {
		return map[string]bool{"runtime-only": true}, nil
	}

	live, err := c.localVolumeBoxIDs(context.Background())
	if err != nil {
		t.Fatalf("localVolumeBoxIDs failed: %v", err)
	}
	if want := map[string]bool{"runtime-only": true}; !reflect.DeepEqual(live, want) {
		t.Errorf("live = %v, want %v", live, want)
	}
}
