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

func TestRunnerAdoptionRequiresMatchingBandwidth(t *testing.T) {
	ctx := t.Context()
	rt, err := boxlite.NewRuntime(boxlite.WithHomeDir(t.TempDir()))
	if err != nil {
		t.Fatal(err)
	}
	defer rt.Close()
	const image = "example.invalid/app:1"
	policy := boxlite.RunnerNetworkPolicy{TxKbps: 20_000, RxKbps: 200_000, TxBurstBytes: 5_242_880, RxBurstBytes: 5_242_880, TxPps: 15_000, RxPps: 25_000, MaxActiveConnections: 1024, MaxNewCps: 100, CpsBurst: 64}
	name := boxlite.WithName("network-replay")
	first, created, err := rt.RunnerGetOrCreate(ctx, image, policy, name)
	if err != nil || !created {
		t.Fatalf("first admission: created=%v err=%v", created, err)
	}
	defer first.Close()
	policy.TxBurstBytes = 1
	replay, created, err := rt.RunnerGetOrCreate(ctx, image, policy, name)
	if err != nil || created || first.ID() != replay.ID() {
		t.Fatalf("same-bandwidth replay: created=%v err=%v", created, err)
	}
	replay.Close()
	policy.TxKbps = 10_000
	if _, _, err := rt.RunnerGetOrCreate(ctx, image, policy, name); err == nil {
		t.Fatal("reused a Box that exceeds the requested bandwidth")
	}
}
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
	unlimited := boxlite.RunnerNetworkPolicy{}
	cancelled, cancel := context.WithCancel(ctx)
	cancel()
	if _, err := rt.RunnerCreate(cancelled, image, key, unlimited, boxlite.WithName("replacement")); !errors.Is(err, context.Canceled) {
		t.Fatalf("cancelled replacement returned %v", err)
	}
	if _, err := rt.RunnerCreate(ctx, "", key, unlimited); err == nil {
		t.Fatal("replacement accepted a missing image")
	}
	isInvalid := func(err error) bool {
		var sdkError *boxlite.Error
		return errors.As(err, &sdkError) && sdkError.Code == boxlite.ErrInvalidArgument
	}
	if _, err := rt.RunnerCreate(ctx, image, key, boxlite.RunnerNetworkPolicy{TxBurstBytes: 1}); !isInvalid(err) {
		t.Errorf("burst without bandwidth returned %v, want invalid argument", err)
	}
	if _, err := rt.RunnerRestore(ctx, source.Path, "invalid", key, boxlite.RunnerNetworkPolicy{CpsBurst: 1}); !isInvalid(err) {
		t.Errorf("CPS burst without rate returned %v, want invalid argument", err)
	}
	for _, invalid := range []string{"", key + "\x00suffix"} {
		if _, err := rt.RunnerCreate(ctx, image, invalid, unlimited); err == nil {
			t.Errorf("create accepted invalid key %q", invalid)
		}
		if _, err := rt.RunnerRestore(ctx, source.Path, "invalid", invalid, unlimited); err == nil {
			t.Errorf("restore accepted invalid key %q", invalid)
		}
	}
	created, err := rt.RunnerCreate(ctx, image, "return/"+key, unlimited, boxlite.WithName("replacement"))
	if err != nil {
		t.Fatal(err)
	}
	defer created.Close()
	if _, err := rt.RunnerCreate(ctx, image, key, unlimited, boxlite.WithName("replacement")); err == nil {
		t.Fatal("replacement adopted a Box with the same name")
	}
	restored, err := rt.RunnerRestore(ctx, source.Path, "candidate", key, unlimited)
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

func TestCheckpointNativeRunnerExportMounts(t *testing.T) {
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
	fields, err := bx.Mount().RunnerExportMounts(ctx)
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
	if len(fields) != 2 || string(fields["mounts"]) != "[]" {
		t.Fatalf("unexpected export fields: %v", fields)
	}
}
