// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

//go:build boxlite_dev

package boxlite

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"slices"
	"testing"
	"time"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/boxlite-ai/runner/pkg/checkpoint"
	"github.com/containerd/errdefs"
	"github.com/google/uuid"
)

func TestOrdinaryExistingNameInReservedNamespaceRemainsUsable(t *testing.T) {
	useDevelopmentVolumeDirectory(t)
	ctx := t.Context()
	client, err := NewClient(ctx, ClientConfig{HomeDir: t.TempDir(), VolumeCleanupDryRun: true})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = client.Close() })
	name := checkpoint.ProtectedAllocationPrefix + "0123456789abcdef0123456789abcdef"
	box, err := client.runtime.Create(ctx, "alpine:latest", sdk.WithName(name), sdk.WithAutoRemove(false))
	if err != nil {
		t.Fatal(err)
	}
	ordinaryID := box.ID()
	box.Close()
	listed, err := client.ListInfo(ctx)
	if err != nil || !slices.ContainsFunc(listed, func(info sdk.BoxInfo) bool { return info.ID == ordinaryID && info.Name == name }) {
		t.Errorf("existing ordinary Box must remain visible: %v", err)
	}
	if _, err := client.GetBox(ctx, name); err != nil {
		t.Errorf("existing ordinary Box must remain accessible: %v", err)
	}
	stop, outbound := true, false
	request := dto.CreateBoxDTO{
		Id: name, Image: "alpine:latest", MemoryQuota: 1, StorageQuota: 1,
		SkipStart: &stop, OutboundEnabled: &outbound,
	}
	if got, _, err := client.Create(ctx, request); err != nil || got != ordinaryID {
		t.Errorf("existing ordinary Box must support create replay: %q (%v)", got, err)
	}
	if err := client.Destroy(ctx, name); err != nil {
		t.Errorf("existing ordinary Box must support deletion: %v", err)
	}
	request.Id = checkpoint.ProtectedAllocationPrefix + uuid.NewString()
	if _, _, err := client.Create(ctx, request); !errdefs.IsInvalidArgument(err) {
		t.Errorf("new ordinary creates must respect the reserved namespace: %v", err)
	}
}

func retirementKey(attempt string) json.RawMessage {
	return json.RawMessage(`{"runner_id":"8137cc0d-5d3f-43b8-aa32-b9304740269e","attempt_id":"` + attempt + `","registration_id":"fixture-registration","registration_revision":"7","policy":{"revision":"fixture-policy","policy":{"mode":"disabled","allow_net":[]}}}`)
}

func TestProtectedStartPayloadPreservesAuthorizedCreateAndRestart(t *testing.T) {
	for _, restart := range []bool{false, true} {
		attempt, generation := uuid.NewString(), uuid.NewString()
		payload := map[string]any{
			"key": retirementKey(attempt), "restart": restart, "recovery_generation": generation,
			"scheme": "https", "host": "8.8.8.8", "port": 443,
		}
		route := &ProtectedProxyRoute{Scheme: "https", Host: "8.8.8.8", Port: 443}
		data, err := checkedStartPayload(payload, attempt, "8137cc0d-5d3f-43b8-aa32-b9304740269e", restart, route)
		if err != nil {
			t.Fatal(err)
		}
		var request struct {
			Restart    bool   `json:"restart"`
			Generation string `json:"recovery_generation"`
		}
		if err := json.Unmarshal(data, &request); err != nil || request.Restart != restart || request.Generation != generation {
			t.Errorf("authorized payload changed: %v", err)
		}
	}
}

func TestProtectedStartRejectsConflictingIdentityBeforeWriting(t *testing.T) {
	useDevelopmentVolumeDirectory(t)
	ctx := t.Context()
	client, err := NewClient(ctx, ClientConfig{HomeDir: t.TempDir(), VolumeCleanupDryRun: true})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = client.Close() })
	for _, conflict := range []string{"box", "runner", "attempt", "claim", "restart", "host", "port", "scheme", "credential", "mutated", "missing", "matching"} {
		t.Run(conflict, func(t *testing.T) {
			boxID, attempt := uuid.NewString(), uuid.NewString()
			request := dto.CreateBoxDTO{Id: boxID, Image: "127.0.0.1:1/test:latest", MemoryQuota: 1, StorageQuota: 1}
			id, err := client.AllocateProtectedPlaceholder(ctx, request, preparationFor(attempt))
			if err != nil {
				t.Fatal(err)
			}
			admission := ProtectedBootAdmission{
				BoxID: boxID, NativeID: id, RunnerID: "8137cc0d-5d3f-43b8-aa32-b9304740269e", StartClaimed: true,
				Route: &ProtectedProxyRoute{Scheme: "https", Host: "8.8.8.8", Port: 443},
			}
			key := retirementKey(attempt)
			switch conflict {
			case "box":
				admission.BoxID = uuid.NewString()
			case "runner":
				admission.RunnerID = uuid.NewString()
			case "attempt":
				key = retirementKey(uuid.NewString())
			case "claim":
				admission.StartClaimed = false
			case "host", "mutated":
				admission.Route.Host = "8.8.4.4"
			case "port":
				admission.Route.Port = 8443
			case "scheme":
				admission.Route.Scheme = "http"
			case "credential":
				if err := json.Unmarshal([]byte(`{"credential":{"username":"fixture","password":"fixture"}}`), admission.Route); err != nil {
					t.Fatal(err)
				}
			case "missing":
				admission.Route = nil
			}
			launch := ProtectedStart{Payload: func(route *ProtectedProxyRoute) (any, error) {
				if conflict == "mutated" {
					route.Host = "8.8.8.8"
				}
				return map[string]any{
					"key": key, "restart": conflict == "restart", "recovery_generation": uuid.NewString(),
					"scheme": "https", "host": "8.8.8.8", "port": 443,
					"doh_url": "https://resolver.example.com/dns-query", "doh_address": "1.1.1.1:443",
				}, nil
			}}
			_, err = client.AuthorizedProtectedBoot(ctx, boxID, attempt, sdk.ProtectedBootStart, launch,
				func(context.Context, string) (ProtectedBootAdmission, error) { return admission, nil })
			matching := conflict == "matching"
			if !matching && !errors.Is(err, errProtectedBox) {
				t.Errorf("expected admission rejection, got %v", err)
			}
			owner, err := client.checkpointOperations().ProtectedAllocation(boxID)
			if err != nil || owner == nil || (matching && owner.BootAttempt != attempt) || (!matching && owner.BootAttempt != "") {
				t.Errorf("conflicting %s changed the Runner owner: %v", conflict, err)
			}
			native, err := client.runtime.Get(ctx, id)
			if err != nil {
				t.Fatal(err)
			}
			defer native.Close()
			if saved, err := native.HasRunnerProtection(ctx); err != nil || saved != matching {
				t.Errorf("conflicting %s changed Runtime state: %v", conflict, err)
			}
		})
	}
}

func TestProtectedNoSpawnRequiresUnstartedOwner(t *testing.T) {
	ctx := t.Context()
	client := &Client{homeDir: t.TempDir()}
	for _, booted := range []bool{false, true} {
		boxID, attempt := uuid.NewString(), uuid.NewString()
		lease, err := client.checkpointOperations().Lock(ctx, boxID)
		if err != nil {
			t.Fatal(err)
		}
		owner := checkpoint.ProtectedAllocation{
			BoxID: boxID, AttemptID: attempt, NativeID: uuid.NewString(), CreatorPID: os.Getpid(),
			BootAttempt: attempt, Booted: booted,
		}
		if err := lease.SaveProtectedAllocation(owner); err != nil {
			t.Fatal(err)
		}
		if err := lease.Close(); err != nil {
			t.Fatal(err)
		}
		grant := func(context.Context, string) (ProtectedBootAdmission, error) {
			return ProtectedBootAdmission{NativeID: owner.NativeID, PreserveAllocation: true}, nil
		}
		result, err := client.AuthorizedProtectedBoot(ctx, boxID, attempt, sdk.ProtectedBootRetire, retirementKey(attempt), grant)
		if err == nil || result != nil {
			t.Errorf("accepted no-spawn for recorded boot, booted=%v", booted)
		}
	}
}

func TestProtectedNoSpawnReplaysAfterPlaceholderRemoval(t *testing.T) {
	useDevelopmentVolumeDirectory(t)
	ctx := t.Context()
	options := ClientConfig{HomeDir: t.TempDir(), VolumeCleanupDryRun: true}
	client, err := NewClient(ctx, options)
	if err != nil {
		t.Fatal(err)
	}
	boxID, attempt := uuid.NewString(), uuid.NewString()
	request := dto.CreateBoxDTO{Id: boxID, Image: "alpine:latest", MemoryQuota: 1, StorageQuota: 1}
	id, err := client.AllocateProtectedPlaceholder(ctx, request, preparationFor(attempt))
	if err != nil {
		t.Fatal(err)
	}
	lease, err := client.checkpointOperations().Lock(ctx, boxID)
	if err != nil {
		t.Fatal(err)
	}
	// Simulate a crash before the final no-spawn receipt reaches disk.
	if err := client.closeProtectedPlaceholder(ctx, lease, boxID, attempt); err != nil {
		t.Fatal(err)
	}
	if err := lease.Close(); err != nil {
		t.Fatal(err)
	}
	if err := client.Close(); err != nil {
		t.Fatal(err)
	}
	reopened, err := NewClient(ctx, options)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = reopened.Close() })
	for _, offered := range []string{"wrong", id, id, "wrong"} {
		grant := func(context.Context, string) (ProtectedBootAdmission, error) {
			return ProtectedBootAdmission{NativeID: offered}, nil
		}
		result, err := reopened.AuthorizedProtectedBoot(ctx, boxID, attempt, sdk.ProtectedBootRetire, retirementKey(attempt), grant)
		if offered == id {
			var evidence protectedEvidence
			if err != nil || json.Unmarshal(result, &evidence) != nil || !evidence.NoSpawn || !evidence.AllocationClosed || evidence.NativeID != id {
				t.Errorf("exact no-spawn replay failed: %v", err)
			}
		} else if err == nil || result != nil {
			t.Error("accepted conflicting native ID across cleanup")
		}
	}
}

func TestProtectedRetirementRejectsConflictingAuthority(t *testing.T) {
	useDevelopmentVolumeDirectory(t)
	ctx := t.Context()
	client, err := NewClient(ctx, ClientConfig{HomeDir: t.TempDir(), VolumeCleanupDryRun: true})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = client.Close() })
	for _, mismatch := range []string{"attempt", "credential", "native ID", "epoch", "claimed epoch"} {
		boxID, attempt := uuid.NewString(), uuid.NewString()
		request := dto.CreateBoxDTO{Id: boxID, Image: "alpine:latest", MemoryQuota: 1, StorageQuota: 1}
		id, err := client.AllocateProtectedPlaceholder(ctx, request, preparationFor(attempt))
		if err != nil {
			t.Fatal(err)
		}
		matching := ProtectedBootAdmission{NativeID: id, StartClaimed: mismatch == "attempt" || mismatch == "claimed epoch"}
		offered := matching
		grant := func(context.Context, string) (ProtectedBootAdmission, error) {
			return offered, nil
		}
		bad := retirementKey(attempt)
		switch mismatch {
		case "attempt":
			bad = retirementKey(uuid.NewString())
		case "credential":
			bad = append(json.RawMessage(`{"credential":{"password":"fixture"},`), retirementKey(attempt)[1:]...)
		case "native ID":
			offered.NativeID = "different-native-box"
		case "epoch", "claimed epoch":
			offered.Epoch = uuid.NewString()
		}
		result, err := client.AuthorizedProtectedBoot(ctx, boxID, attempt, sdk.ProtectedBootRetire, bad, grant)
		if err == nil || result != nil {
			t.Errorf("accepted invalid retirement with conflicting %s", mismatch)
		}
		lease, err := client.checkpointOperations().Lock(ctx, boxID)
		if err != nil {
			t.Fatal(err)
		}
		if proof, err := lease.ProtectedRetirement(attempt); err != nil || proof != nil {
			t.Errorf("invalid retirement published a receipt: %v", err)
		}
		if closed, err := lease.ProtectedAllocationClosed(attempt); err != nil || closed {
			t.Errorf("invalid retirement closed allocation: %v", err)
		}
		if err := lease.Close(); err != nil {
			t.Fatal(err)
		}
		if _, err := client.runtime.GetInfo(ctx, id); err != nil {
			t.Errorf("invalid retirement removed Box: %v", err)
			continue
		}
		handle, err := client.runtime.Get(ctx, id)
		if err != nil {
			t.Fatal(err)
		}
		receipt, readErr := handle.RunnerProtectedBoot(ctx, sdk.ProtectedBootRead, retirementKey(attempt))
		handle.Close()
		if readErr == nil || receipt != nil {
			t.Errorf("conflicting %s retired the native reservation", mismatch)
		}
		offered = matching
		if _, err := client.AuthorizedProtectedBoot(ctx, boxID, attempt, sdk.ProtectedBootRetire, retirementKey(attempt), grant); err != nil {
			t.Fatal(err)
		}
	}
}

func TestProtectedAllocationClosesExactAttemptAcrossRunnerRestart(t *testing.T) {
	useDevelopmentVolumeDirectory(t)
	ctx := t.Context()
	cfg := ClientConfig{HomeDir: t.TempDir(), VolumeCleanupDryRun: true}
	client, err := NewClient(ctx, cfg)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		if client != nil {
			_ = client.Close()
		}
	})
	boxID, first, second := uuid.NewString(), uuid.NewString(), uuid.NewString()
	request := dto.CreateBoxDTO{Id: boxID, Image: "alpine:latest", MemoryQuota: 1, StorageQuota: 1}

	if err := retireUnstartedAllocation(t, ctx, client, boxID, first); err != nil {
		t.Fatalf("close before allocation: %v", err)
	}
	if _, err := client.AllocateProtectedPlaceholder(ctx, request, preparationFor(first)); !errdefs.IsFailedPrecondition(err) {
		t.Fatalf("closed attempt must not allocate: %v", err)
	}
	nativeID, err := client.AllocateProtectedPlaceholder(ctx, request, preparationFor(second))
	if err != nil || nativeID == "" {
		t.Fatalf("allocate exact second attempt: %q, %v", nativeID, err)
	}
	if got, err := client.AllocateProtectedPlaceholder(ctx, request, preparationFor(second)); err != nil || got != nativeID {
		t.Fatalf("duplicate must use %q, got %q: %v", nativeID, got, err)
	}
	if _, err := client.Start(ctx, boxID, nil, nil); !errors.Is(err, errProtectedBox) {
		t.Fatalf("ordinary Start must refuse the configured allocation: %v", err)
	}
	if _, err := client.Start(ctx, nativeID, nil, nil); !errors.Is(err, errProtectedBox) {
		t.Errorf("ordinary Start must refuse the native ID before preparing mounts: %v", err)
	}
	handle, err := client.runtime.Get(ctx, nativeID)
	if err != nil {
		t.Fatal(err)
	}
	err = handle.Start(ctx)
	handle.Close()
	if !sdk.IsInvalidState(err) {
		t.Fatalf("the common Runtime start path must also refuse the allocation: %v", err)
	}
	if err := client.Destroy(ctx, nativeID); !errors.Is(err, errProtectedBox) {
		t.Fatalf("ordinary destroy must refuse the native ID: %v", err)
	}
	checkpointBackend := nativeCheckpointRecovery{client: client, target: nativeID}
	if _, err := checkpointBackend.Lookup(ctx, nativeID); !errors.Is(err, errProtectedBox) {
		t.Fatalf("ordinary checkpoint recovery must refuse the native ID: %v", err)
	}
	setBooted := func(booted bool) {
		lease, err := client.checkpointOperations().Lock(ctx, boxID)
		if err != nil {
			t.Fatal(err)
		}
		defer lease.Close()
		allocation, err := lease.ProtectedAllocation()
		if err != nil || allocation == nil {
			t.Fatalf("missing exact allocation: %v", err)
		}
		allocation.Booted = booted
		allocation.BootAttempt = ""
		if booted {
			allocation.BootAttempt = second
		}
		if err := lease.SaveProtectedAllocation(*allocation); err != nil {
			t.Fatal(err)
		}
	}
	setBooted(true)
	if err := client.Destroy(ctx, boxID); !errors.Is(err, errProtectedBox) {
		t.Errorf("ordinary destroy must refuse the confirmed logical ID: %v", err)
	}
	setBooted(false)
	if err := client.Close(); err != nil {
		t.Fatal(err)
	}
	client, err = NewClient(ctx, cfg)
	if err != nil {
		t.Fatal(err)
	}
	if err := retireUnstartedAllocation(t, ctx, client, boxID, first); err != nil {
		t.Fatalf("replay closure for old attempt: %v", err)
	}
	if got, err := client.AllocateProtectedPlaceholder(ctx, request, preparationFor(second)); err != nil || got != nativeID {
		t.Fatalf("old closure must retain the other allocation %q, got %q: %v", nativeID, got, err)
	}
	if err := retireUnstartedAllocation(t, ctx, client, boxID, second); err != nil {
		t.Fatalf("close the matching allocation: %v", err)
	}
	if _, err := client.runtime.GetInfo(ctx, nativeID); !sdk.IsNotFound(err) {
		t.Fatalf("closure must prove native absence: %v", err)
	}
}

func TestProtectedCloseRetainsMountReacquiredByOrdinaryStart(t *testing.T) {
	useDevelopmentVolumeDirectory(t)
	ctx := t.Context()
	client, err := NewClient(ctx, ClientConfig{HomeDir: t.TempDir()})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = client.Close() })
	protectedID, ordinaryID, attempt, volumeID := uuid.NewString(), uuid.NewString(), uuid.NewString(), uuid.NewString()
	mount := volumeRootPath(volumeID)
	if err := os.Mkdir(mount, 0700); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.Remove(mount) })
	fixture := t.TempDir()
	t.Setenv("PATH", fixture+string(os.PathListSeparator)+os.Getenv("PATH"))
	t.Setenv("PR08_VOLUME_PATH", mount)
	t.Setenv("PR08_VOLUME_FIXTURE", fixture)
	for name, script := range map[string]string{
		"mountpoint": `#!/bin/sh
for arg do last="$arg"; done
[ "$last" = "$PR08_VOLUME_PATH" ] || exit 2
if [ -f "$PR08_VOLUME_FIXTURE/armed" ]; then
  : > "$PR08_VOLUME_FIXTURE/entered"
  until [ -f "$PR08_VOLUME_FIXTURE/resume" ]; do /bin/sleep 0.01; done
fi
exit 0
`,
		"umount": `#!/bin/sh
for arg do
  if [ "$arg" = "$PR08_VOLUME_PATH" ]; then : > "$PR08_VOLUME_FIXTURE/unmounted"; fi
done
exit 1
`,
	} {
		if err := os.WriteFile(filepath.Join(fixture, name), []byte(script), 0700); err != nil {
			t.Fatal(err)
		}
	}
	writeSignal := func(name string) error { return os.WriteFile(filepath.Join(fixture, name), nil, 0600) }
	t.Cleanup(func() { _ = writeSignal("resume") })
	t.Cleanup(func() { _ = client.removeBoxVolumeMountRecord(ctx, ordinaryID) })
	request := dto.CreateBoxDTO{
		Id: protectedID, Image: "alpine:latest", MemoryQuota: 1, StorageQuota: 1,
		Volumes: []dto.VolumeDTO{{VolumeId: volumeID, MountPath: "/work"}},
	}
	if _, err := client.AllocateProtectedPlaceholder(ctx, request, preparationFor(attempt)); err != nil {
		t.Fatal(err)
	}
	owner := (checkpoint.ProtectedAllocation{BoxID: protectedID, AttemptID: attempt}).NativeName()
	t.Cleanup(func() { _ = client.removeBoxVolumeMountRecord(ctx, owner) })
	if err := writeSignal("armed"); err != nil {
		t.Fatal(err)
	}
	prepared := make(chan error, 1)
	go func() {
		prepared <- client.ensureVolumeMountsFromMetadata(ctx, ordinaryID, map[string]string{
			"volumes": `[{"volumeId":"` + volumeID + `","mountPath":"/work"}]`,
		})
	}()
	deadline := time.Now().Add(4 * time.Second)
	for {
		if _, err := os.Stat(filepath.Join(fixture, "entered")); err == nil {
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("ordinary Start did not begin reacquiring the shared volume")
		}
		time.Sleep(10 * time.Millisecond)
	}
	closed := make(chan error, 1)
	go func() { closed <- retireUnstartedAllocation(t, ctx, client, protectedID, attempt) }()
	protectedRecord := filepath.Join(getVolumeMountRecordDir(), owner+".json")
	for {
		if _, err := os.Stat(protectedRecord); errors.Is(err, os.ErrNotExist) {
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("exact close did not reach shared cleanup while ordinary Start was held")
		}
		time.Sleep(10 * time.Millisecond)
	}
	if err := writeSignal("resume"); err != nil {
		t.Fatal(err)
	}
	if err := <-prepared; err != nil {
		t.Fatal(err)
	}
	if err := <-closed; err != nil {
		t.Fatal(err)
	}
	if _, err := os.Stat(filepath.Join(fixture, "unmounted")); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("exact cleanup must retain the mount reused by ordinary Start: %v", err)
	}
	references, err := client.getRecordedVolumeMounts()
	if err != nil || !references[mount] {
		t.Fatalf("ordinary Start must retain its published mount reference: %v", err)
	}
}

func preparationFor(attempt string) ProtectedPreparation {
	return ProtectedPreparation{
		AttemptID: attempt, Fingerprint: "fixture-" + attempt,
		Authorize: func(context.Context) error { return nil },
	}
}

func retireUnstartedAllocation(t *testing.T, ctx context.Context, client *Client, boxID, attempt string) error {
	t.Helper()
	key := retirementKey(attempt)
	result, err := client.AuthorizedProtectedBoot(ctx, boxID, attempt, sdk.ProtectedBootRetire, key,
		func(context.Context, string) (ProtectedBootAdmission, error) { return ProtectedBootAdmission{}, nil })
	if err != nil {
		return err
	}
	var evidence protectedEvidence
	if err := json.Unmarshal(result, &evidence); err != nil {
		return err
	}
	if evidence.Outcome != "retired" || !evidence.AllocationClosed || !evidence.NoSpawn {
		return errors.New("retirement did not prove the stopped allocation was closed")
	}
	return nil
}
