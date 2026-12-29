//go:build boxlite_dev && boxlite_integration && boxlite_runner

package archive_test

import (
	"context"
	"encoding/json"
	"errors"
	"strings"
	"testing"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
)

func TestCheckpointNativeRunnerOwnership(t *testing.T) {
	ctx := t.Context()
	rt, err := boxlite.NewRuntime(boxlite.WithHomeDir(t.TempDir()))
	if err != nil {
		t.Fatal(err)
	}
	defer rt.Close()
	image := "example.invalid/app@sha256:" + strings.Repeat("a", 64)
	source := checkpointSourceFixture(t, image)
	const key = "target/1/operation"
	cancelled, cancel := context.WithCancel(ctx)
	cancel()
	if _, err := rt.RunnerCreate(cancelled, image, key, boxlite.WithName("replacement")); !errors.Is(err, context.Canceled) {
		t.Fatalf("cancelled replacement returned %v", err)
	}
	if _, err := rt.RunnerCreate(ctx, "", key); err == nil {
		t.Fatal("replacement accepted a missing image")
	}
	for _, invalid := range []string{"", key + "\x00suffix"} {
		if _, err := rt.RunnerCreate(ctx, image, invalid); err == nil {
			t.Errorf("create accepted invalid key %q", invalid)
		}
		if _, err := rt.RunnerRestore(ctx, source.Path, "invalid", invalid); err == nil {
			t.Errorf("restore accepted invalid key %q", invalid)
		}
	}
	created, err := rt.RunnerCreate(ctx, image, "return/"+key, boxlite.WithName("replacement"))
	if err != nil {
		t.Fatal(err)
	}
	defer created.Close()
	if _, err := rt.RunnerCreate(ctx, image, key, boxlite.WithName("replacement")); err == nil {
		t.Fatal("replacement adopted a Box with the same name")
	}
	restored, err := rt.RunnerRestore(ctx, source.Path, "candidate", key)
	if err != nil {
		t.Fatal(err)
	}
	defer restored.Close()
	if !created.RunnerMatchesRestore("return/"+key) || created.RunnerMatchesRestore(key) {
		t.Error("replacement must own only its return key")
	}
	if !restored.RunnerMatchesRestore(key) || restored.RunnerMatchesRestore(key+"\x00suffix") || restored.RunnerMatchesRestore("return/"+key) {
		t.Error("candidate must own only the complete restore key")
	}

	path, err := restored.Export(ctx, t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	plain, err := rt.Import(ctx, path, "copy")
	if err != nil {
		t.Fatal(err)
	}
	defer plain.Close()
	if plain.RunnerMatchesRestore(key) {
		t.Error("exported archive transferred native restore ownership")
	}
	restored.Close()
	if restored.RunnerMatchesRestore(key) {
		t.Error("closed handle verified ownership")
	}
}

func TestCheckpointNativeRunnerMigrationOwnership(t *testing.T) {
	ctx := t.Context()
	rt, err := boxlite.NewRuntime(boxlite.WithHomeDir(t.TempDir()))
	if err != nil {
		t.Fatal(err)
	}
	defer rt.Close()
	source := checkpointSourceFixture(t, "example.invalid/app@sha256:"+strings.Repeat("a", 64))
	bx, err := rt.Import(ctx, source.Path, "source")
	if err != nil {
		t.Fatal(err)
	}
	defer bx.Close()
	const operation = "05e0a7ab-e4d9-418b-aac4-6e3fdc094301"
	const job = "2fec95fb-a213-4d35-bbc6-329846811488"
	const otherID = "39df8a1e-4982-4b17-b369-b633315f432f"
	const key = operation + ":" + job
	for _, invalid := range []string{"", operation, key + "\x00suffix", key + "\xff", key + ":extra"} {
		if _, err := bx.RunnerExport(ctx, t.TempDir(), invalid); err == nil {
			t.Fatalf("export accepted invalid key %q", invalid)
		}
	}
	if err := bx.RunnerCheckStart(ctx); err != nil {
		t.Fatal(err)
	}
	if err := bx.RunnerCheckMigration(ctx, ""); err == nil {
		t.Fatal("empty migration key passed as a start check")
	}
	path, err := bx.RunnerExport(ctx, t.TempDir(), key)
	if err != nil {
		t.Fatal(err)
	}
	if err := bx.RunnerCheckStart(ctx); err == nil {
		t.Fatal("source admitted a start after capture")
	}
	candidate, err := rt.Import(ctx, path, "copy")
	if err != nil {
		t.Fatal(err)
	}
	defer candidate.Close()
	if err := candidate.RunnerCheckStart(ctx); err != nil {
		t.Fatalf("archive transferred the source restriction: %v", err)
	}
	if err := candidate.RunnerRemoveMigration(ctx, key); err == nil {
		t.Fatal("source key removed the imported copy")
	}
	for _, other := range []string{operation + ":" + otherID, otherID + ":" + job, key + "\x00suffix"} {
		if err := bx.RunnerCheckMigration(ctx, other); err == nil {
			t.Fatalf("receipt matched a different transfer %q", other)
		}
		if err := bx.RunnerRemoveMigration(ctx, other); err == nil {
			t.Fatalf("removal accepted a different transfer %q", other)
		}
		// A stale rollback is idempotent. A malformed key must never reach native code.
		err := bx.RunnerReleaseMigration(ctx, other)
		if (err != nil) != strings.ContainsRune(other, 0) {
			t.Fatalf("unexpected rollback result for %q: %v", other, err)
		}
		if err := bx.RunnerCheckMigration(ctx, key); err != nil {
			t.Fatalf("source lost its restriction after stale cleanup: %v", err)
		}
	}
	if err := bx.RunnerReleaseMigration(ctx, key); err != nil {
		t.Fatal(err)
	}
	if err := bx.RunnerCheckStart(ctx); err != nil {
		t.Fatalf("rollback left source blocked: %v", err)
	}
	if err := bx.RunnerRemoveMigration(ctx, key); err == nil {
		t.Fatal("rollback allowed later removal")
	}
	const retry = operation + ":" + otherID
	if _, err := bx.RunnerExport(ctx, t.TempDir(), retry); err != nil {
		t.Fatal(err)
	}
	if err := bx.RunnerRemoveMigration(ctx, retry); err != nil {
		t.Fatal(err)
	}
	if _, err := rt.GetInfo(ctx, bx.ID()); !boxlite.IsNotFound(err) {
		t.Fatalf("source survived committed cleanup: %v", err)
	}
}

func TestCheckpointNativeRunnerMigrationSource(t *testing.T) {
	ctx := t.Context()
	rt, err := boxlite.NewRuntime(boxlite.WithHomeDir(t.TempDir()))
	if err != nil {
		t.Fatal(err)
	}
	defer rt.Close()
	host := t.TempDir()
	bx, err := rt.Create(ctx, "example.invalid/app:1", boxlite.WithBindMountReadOnly(host, "/opt/tools"))
	if err != nil {
		t.Fatal(err)
	}
	defer bx.Close()
	fields, err := bx.RunnerMigrationSource(ctx)
	if err != nil {
		t.Fatal(err)
	}
	var binds []struct {
		Host     string `json:"host_path"`
		Guest    string `json:"guest_path"`
		ReadOnly bool   `json:"read_only"`
	}
	if err := json.Unmarshal(fields["volumes"], &binds); err != nil {
		t.Fatal(err)
	}
	if len(binds) != 1 || binds[0].Host != host || binds[0].Guest != "/opt/tools" || !binds[0].ReadOnly {
		t.Fatalf("export changed the read-only bind: %+v", binds)
	}
	if len(fields) != 3 || string(fields["mounts"]) != "[]" || string(fields["secretNames"]) != "[]" {
		t.Fatalf("unexpected export fields: %v", fields)
	}
}
