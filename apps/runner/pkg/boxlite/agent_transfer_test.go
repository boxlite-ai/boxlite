// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"context"
	"os"
	"path/filepath"
	"testing"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
)

func TestManagedTransferAfterSourceDeletion(t *testing.T) {
	source := t.TempDir()
	destination := t.TempDir()
	installOpenCodeFixture(t, source)
	writeAgentFixture(t, filepath.Join(destination, codexTarget), codexFiles...)
	a, err := (&Client{testAgentRoot: source}).planAgentMounts(nil)
	if err != nil {
		t.Fatal(err)
	}
	relative, err := filepath.Rel(source, a.source)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.RemoveAll(source); err != nil {
		t.Fatal(err)
	}
	b, err := (&Client{testAgentRoot: destination}).planAgentMounts(nil)
	if err != nil {
		t.Fatal(err)
	}
	if b.source != filepath.Join(destination, relative) || b.openCode {
		t.Fatalf("destination installation %q cannot supply the archived bind %q", b.source, relative)
	}
}

func TestManagedCodexAfterNativeIDChange(t *testing.T) {
	box := serviceBox{id: "native-A", exec: func(context.Context, string, ...string) (*sdk.ExecResult, error) {
		return &sdk.ExecResult{Stdout: "live"}, nil
	}}
	dir := filepath.Join(t.TempDir(), codexTarget)
	writeAgentFixture(t, dir, codexFiles...)
	if err := prepareCodex(t.Context(), box, dir); err != nil {
		t.Fatal(err)
	}
	box.id = "native-B"
	if err := prepareCodex(t.Context(), box, dir); err != nil {
		t.Fatalf("local service after native ID change: %v", err)
	}
	if err := os.RemoveAll(dir); err != nil {
		t.Fatal(err)
	}
	if err := prepareCodex(t.Context(), box, dir); !sdk.IsInvalidState(err) {
		t.Fatalf("missing installation accepted: %v", err)
	}
}
