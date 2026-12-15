// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"errors"
	"os"
	"path/filepath"
	"testing"

	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/containerd/errdefs"
)

func TestOpenCodeMount(t *testing.T) {
	must := func(err error) {
		t.Helper()
		if err != nil {
			t.Fatal(err)
		}
	}
	root := t.TempDir()
	owner := uint32(os.Getuid())
	mount, err := openCodeMount(root, owner, nil)
	must(err)
	if mount != nil {
		t.Fatal("unexpected bind on unprovisioned Runner")
	}

	dir := filepath.Join(root, openCodeTarget)
	release := filepath.Join(dir, "2.2.2", "linux-amd64")
	must(os.MkdirAll(release, 0o755))
	current := filepath.Join(dir, "current")
	if mount, err := openCodeMount(root, owner, nil); mount != nil || !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("release without current link: mount present=%t, err=%v", mount != nil, err)
	}
	must(os.Symlink(release, current))
	_, err = openCodeMount(root, owner, nil)
	if err == nil {
		t.Fatal("accepted unsafe or incomplete installation")
	}
	for _, name := range []string{"opencode", "LICENSE", "common.sh", "setup.sh", "start.sh"} {
		must(os.WriteFile(filepath.Join(release, name), []byte(name), 0o555))
	}
	mount, err = openCodeMount(root, owner, []dto.VolumeDTO{{MountPath: openCodeTarget + "-data"}})
	must(err)
	if mount == nil {
		t.Fatal("missing bind for verified release")
	}
	for _, path := range []string{"/", "/opt", "/opt/boxlite/tmp/../agents", openCodeTarget, openCodeTarget + "/setup.sh"} {
		_, err = openCodeMount(root, owner, []dto.VolumeDTO{{MountPath: path}})
		if !errors.Is(err, errdefs.ErrInvalidArgument) {
			t.Fatalf("overlap %s: got %v", path, err)
		}
	}
	_, err = openCodeMount(root, owner+1, nil)
	if err == nil {
		t.Fatal("accepted unsafe or incomplete installation")
	}
	must(os.Chmod(release, 0o777))
	_, err = openCodeMount(root, owner, nil)
	if err == nil {
		t.Fatal("accepted unsafe or incomplete installation")
	}
	must(os.Chmod(release, 0o755))
	must(os.Remove(current))
	must(os.Symlink(root, current))
	_, err = openCodeMount(root, owner, nil)
	if err == nil {
		t.Fatal("accepted unsafe or incomplete installation")
	}
}
