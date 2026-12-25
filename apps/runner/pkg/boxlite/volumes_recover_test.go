// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"reflect"
	"testing"
)

// RecoverVolumeMounts runs before anything can dispatch a Box, so a record
// naming no local Box is provably stale: keeping it would wedge the instance's
// reclaim forever, because the steady state cannot tell it from a live
// reference. These cases pin the prune rule and its refusal on unknown state.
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

		c.RecoverVolumeMounts(ctx)

		if _, err := os.Stat(recordPath("gone")); !os.IsNotExist(err) {
			t.Errorf("the stale record survived recovery (stat err: %v)", err)
		}
		if _, err := os.Stat(root); !os.IsNotExist(err) {
			t.Errorf("the orphaned filestore root %s was not reclaimed (stat err: %v)", root, err)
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
}
