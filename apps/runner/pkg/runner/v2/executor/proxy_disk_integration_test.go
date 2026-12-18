// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

//go:build boxlite_dev && boxlite_integration

package executor

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"

	apiclient "github.com/boxlite-ai/boxlite/libs/api-client-go"
	"github.com/boxlite-ai/runner/cmd/runner/config"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/boxlite-ai/runner/pkg/backend"
	bl "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/boxlite-ai/runner/pkg/checkpoint"
	"github.com/google/uuid"
)

type diskReplay struct {
	Request                                 ProxyWork
	Source                                  bl.ProtectedCheckpointSource
	Registration, Attempt, NativeID, Digest string
}

func TestRunnerFreshAndRestoredDisksVM(t *testing.T) {
	t.Setenv("ENVIRONMENT", "development")
	t.Setenv("BOXLITE_API_URL", "https://example.invalid")
	t.Setenv("BOXLITE_RUNNER_TOKEN", "test-token")
	t.Setenv("RUNNER_DOMAIN", "runner.example.invalid")
	if _, err := config.GetConfig(); err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Minute)
	defer cancel()
	must := func(err error) {
		t.Helper()
		if err != nil {
			t.Fatal(err)
		}
	}
	home := os.Getenv("BOXLITE_TEST_DISK_CHILD")
	restart := home == ""
	var saved diskReplay
	if restart {
		dir, err := os.MkdirTemp("/tmp", "bl-disk-")
		must(err)
		home = dir
		defer os.RemoveAll(home)
		binary, err := os.Executable()
		must(err)
		child := exec.CommandContext(ctx, binary, "-test.run=^TestRunnerFreshAndRestoredDisksVM$", "-test.v")
		child.Env = append(os.Environ(), "BOXLITE_TEST_DISK_CHILD="+home)
		output, err := child.CombinedOutput()
		t.Log(string(output))
		must(err)
		raw, err := os.ReadFile(filepath.Join(home, "replay.json"))
		must(err)
		must(json.Unmarshal(raw, &saved))
	}
	cfg := bl.ClientConfig{HomeDir: home, VolumeCleanupDryRun: true}
	image := "alpine:3.21"
	if registry := os.Getenv("BOXLITE_TEST_REGISTRY"); registry != "" {
		cfg.InsecureRegistries = []string{registry}
		image = registry + "/library/" + image
	}
	client, err := bl.NewClient(ctx, cfg)
	must(err)
	defer client.Close()
	cpu, outbound := 1.0, true
	create := dto.CreateBoxDTO{
		Id: "DirectBox001", Image: image, CpuQuota: &cpu, MemoryQuota: 1, StorageQuota: 2, OutboundEnabled: &outbound,
		Entrypoint: []string{"sleep"}, Cmd: []string{"3600"},
	}
	guest := func(target, command string, args ...string) string {
		t.Helper()
		out, err := client.Exec(ctx, target, command, args...)
		must(err)
		if out.ExitCode != 0 {
			t.Fatalf("guest %s: %d %s", command, out.ExitCode, out.StdErr)
		}
		return strings.TrimSpace(out.StdOut)
	}
	runner, registration := uuid.NewString(), uuid.NewString()
	if restart {
		runner, registration = saved.Source.RunnerID, saved.Registration
	}
	store := &diskStore{}
	e := &Executor{backend: backend.NewBoxliteAdapter(client), archiveStore: store, checkpointWorkDir: filepath.Join(home, "work", "archives")}
	claim := func(_ context.Context, c ProxyClaim) (bl.ProtectedBootAdmission, error) {
		if c.RunnerID != runner || c.Fingerprint == "" {
			return bl.ProtectedBootAdmission{}, fmt.Errorf("unexpected claim")
		}
		return bl.ProtectedBootAdmission{BoxID: c.BoxID, RunnerID: runner}, nil
	}
	work := func(target, op string, body any) ProxyWork {
		raw, err := json.Marshal(body)
		must(err)
		return ProxyWork{ID: uuid.NewString(), RunnerID: runner, BoxID: target, Operation: op, Body: string(raw), Nonce: base64.RawURLEncoding.EncodeToString([]byte(strings.ReplaceAll(uuid.NewString(), "-", "")))}
	}
	identity := func(attempt string) json.RawMessage {
		return json.RawMessage(fmt.Sprintf(`{"runner_id":%q,"attempt_id":%q,"registration_id":%q,"registration_revision":"7","policy":{"revision":"disk-policy","policy":{"mode":"enabled","allow_net":["example.com"]}}}`, runner, attempt, registration))
	}
	boot := func(target, native, attempt string) (bl.ProtectedCheckpointSource, func()) {
		t.Helper()
		key := identity(attempt)
		generation := uuid.NewString()
		payload := work(target, "start", map[string]any{"key": key, "recovery_generation": generation})
		source := bl.ProtectedCheckpointSource{BoxID: target, NativeID: native, RunnerID: runner, AttemptID: attempt}
		authorize := func(ctx context.Context, c ProxyClaim) (bl.ProtectedBootAdmission, error) {
			result, err := claim(ctx, c)
			if err != nil || c.NativeID != native {
				return result, fmt.Errorf("unexpected native Box")
			}
			result.NativeID, result.StartClaimed, result.PreserveAllocation, result.Epoch = native, true, true, source.Epoch
			if c.Operation == "start" {
				result.Route = &bl.ProtectedProxyRoute{Scheme: "https", Host: "proxy.example.com", Port: 443}
			}
			return result, nil
		}
		response, err := e.ExecuteProxyBoot(ctx, payload, authorize)
		must(err)
		var evidence struct {
			Outcome  string          `json:"outcome"`
			Epoch    *string         `json:"epoch"`
			NativeID string          `json:"nativeId"`
			Key      json.RawMessage `json:"key"`
		}
		must(json.Unmarshal(response.Receipt, &evidence))
		if evidence.Outcome != "confirmed" || evidence.Epoch == nil || evidence.NativeID != native {
			t.Fatal("missing protected boot receipt")
		}
		var binding struct {
			Registration string `json:"registration_id"`
			Revision     string `json:"registration_revision"`
		}
		must(json.Unmarshal(evidence.Key, &binding))
		if binding.Registration != registration || binding.Revision != "7" {
			t.Fatal("boot did not use the captured proxy version")
		}
		source.Epoch = *evidence.Epoch
		read, err := e.ExecuteProxyBoot(ctx, work(target, "receipt", key), authorize)
		must(err)
		if !bytes.Equal(read.Receipt, response.Receipt) {
			t.Fatal("readback did not recover the exact boot receipt")
		}
		release := func(epoch string) (ProxyBootResult, error) {
			return e.ExecuteProxyBoot(ctx, work(target, "release-gate", map[string]any{
				"key": key, "epoch": epoch, "generation": generation,
			}), authorize)
		}
		if _, err := release(uuid.NewString()); err == nil {
			t.Fatal("a different epoch opened the traffic gate")
		}
		gate, err := release(source.Epoch)
		must(err)
		var open struct {
			Generation string
			Closed     *bool
			Sealed     *bool
		}
		must(json.Unmarshal(gate.Receipt, &open))
		if open.Closed == nil || *open.Closed || open.Sealed == nil || *open.Sealed || open.Generation != generation || gate.NativeID != native {
			t.Fatal("missing exact release receipt")
		}
		observed, err := e.ExecuteProxyBoot(ctx, work(target, "managed-route", map[string]any{
			"runner_id": runner, "epoch": source.Epoch, "command": map[string]string{"operation": "inspect"},
		}), authorize)
		must(err)
		var state struct {
			Epoch  string
			Runner string `json:"runner_id"`
		}
		must(json.Unmarshal(observed.Receipt, &state))
		if state.Epoch != source.Epoch || state.Runner != runner || observed.NativeID != native {
			t.Fatal("route observation does not identify the running owner")
		}
		return source, func() {
			t.Helper()
			_, err := e.ExecuteProxyBoot(ctx, work(target, "retire", key), authorize)
			must(err)
		}
	}
	if restart {
		replayed, err := e.ExecuteProxyBoot(ctx, saved.Request, claim)
		must(err)
		if replayed.NativeID != saved.NativeID || store.downloads != 0 {
			t.Fatal("recovery failed to adopt the exact imported disk")
		}
		target := saved.Request.BoxID
		next, retireRestored := boot(target, replayed.NativeID, saved.Attempt)
		if next.Epoch == saved.Source.Epoch {
			t.Fatal("restore reused the source boot epoch")
		}
		if got := guest(target, "sha256sum", "/root/disk-probe"); got != saved.Digest {
			t.Fatalf("restored guest checksum %q, want %q", got, saved.Digest)
		}
		retireRestored()
		t.Log("restored guest retained the original probe checksum across Runner processes")
		return
	}
	direct, err := json.Marshal(create)
	must(err)
	payload := string(direct)
	_, err = e.executeJob(ctx, &apiclient.Job{Id: uuid.NewString(), ResourceId: create.Id, ResourceType: "BOX", Type: apiclient.JOBTYPE_CREATE_BOX, Payload: &payload})
	must(err)
	guest(create.Id, "true")
	must(client.Destroy(ctx, create.Id))
	t.Log("ordinary fresh guest executed a command")
	create.Id = "ProxyBoot001"
	attempt := uuid.NewString()
	prepare := work(create.Id, "prepare", map[string]any{"key": identity(attempt), "configuration": create})
	for _, invalid := range []bl.ProtectedBootAdmission{
		{RunnerID: uuid.NewString(), BoxID: create.Id},
		{RunnerID: runner, BoxID: "WrongBox0001"},
		{RunnerID: runner, BoxID: create.Id, Route: &bl.ProtectedProxyRoute{Host: "example.invalid"}},
	} {
		_, err := e.ExecuteProxyBoot(ctx, prepare, func(context.Context, ProxyClaim) (bl.ProtectedBootAdmission, error) {
			return invalid, nil
		})
		if err == nil {
			t.Fatal("accepted a conflicting grant or delivered credentials during preparation")
		}
	}
	boxes, err := client.ListInfo(ctx)
	must(err)
	if len(boxes) != 0 {
		t.Fatal("rejected grants created a Box")
	}
	prepared, err := e.ExecuteProxyBoot(ctx, prepare, claim)
	must(err)
	repeated, err := e.ExecuteProxyBoot(ctx, prepare, claim)
	must(err)
	if repeated.NativeID == "" || repeated.NativeID != prepared.NativeID {
		t.Fatal("repeated preparation created another allocation")
	}
	source, retire := boot(create.Id, prepared.NativeID, attempt)
	token := uuid.NewString()
	guest(create.Id, "sh", "-c", `printf %s "$1" > /root/disk-probe && sync`, "sh", token)
	want := guest(create.Id, "sha256sum", "/root/disk-probe")
	if !strings.HasPrefix(want, diskDigest([]byte(token))) {
		t.Fatal("fresh guest did not persist the probe")
	}
	retire()
	t.Log("protected fresh guest wrote and synced the probe")

	allowCapture := func(context.Context) error { return nil }
	stale := source
	stale.Epoch = uuid.NewString()
	if _, err := client.ExportProtectedCheckpoint(ctx, stale, t.TempDir(), allowCapture); err == nil {
		t.Fatal("accepted stale boot evidence")
	}
	ref := checkpoint.Reference{CheckpointID: uuid.NewString(), ExportJobID: uuid.NewString(), SourceBoxID: create.Id, Kind: "disk", ArcPath: "gs://archives/" + uuid.NewString() + ".boxlite"}
	capture, err := e.ExecuteProxyBoot(ctx, work(create.Id, "capture", map[string]any{"reference": ref, "source": source}),
		func(ctx context.Context, c ProxyClaim) (bl.ProtectedBootAdmission, error) {
			answer, err := claim(ctx, c)
			answer.NativeID = source.NativeID
			return answer, err
		})
	must(err)
	var artifact checkpoint.Artifact
	must(json.Unmarshal(capture.Receipt, &artifact))
	if artifact.Reference != ref || capture.NativeID != source.NativeID {
		t.Fatal("wrong disk capture identity")
	}
	_, err = (checkpoint.Artifacts{Root: e.checkpointWorkDir}).Upload(ctx, artifact, store)
	must(err)
	target := "ProxyDisk001"
	req := checkpoint.RestoreRequest{
		OperationID: uuid.NewString(), Sequence: 1, Target: target, Mode: "create",
		Archive:     artifact,
		PlatformEnv: map[string]string{"BOXLITE_BOX_ID": target},
	}
	recovery := uuid.NewString()
	job := work(target, "prepare", map[string]any{"key": identity(recovery), "restore": req})
	blocked := false
	_, err = e.ExecuteProxyBoot(ctx, job, func(ctx context.Context, c ProxyClaim) (bl.ProtectedBootAdmission, error) {
		if c.Recheck {
			blocked = true
			return bl.ProtectedBootAdmission{}, fmt.Errorf("interrupt before native commit")
		}
		return claim(ctx, c)
	})
	if err == nil || !blocked || store.downloads != 1 {
		t.Fatal("missing pre-import authorization")
	}
	imported, err := e.ExecuteProxyBoot(ctx, job, claim)
	restored := imported.NativeID
	must(err)
	// Model an interruption after the native transaction but before the Runner
	// recorded its result. Reopen the actual store without a usable download.
	lease, err := (checkpoint.Operations{Root: filepath.Join(home, "work", "checkpoint-operations")}).Lock(ctx, target)
	must(err)
	owner, err := lease.ProtectedAllocation()
	if err != nil || owner == nil || owner.NativeID != restored {
		lease.Close()
		t.Fatalf("missing restore owner: %v", err)
	}
	owner.NativeID = ""
	err = lease.SaveProtectedAllocation(*owner)
	lease.Close()
	must(err)
	raw, err := json.Marshal(diskReplay{
		Request: job, Source: source, Registration: registration,
		Attempt: recovery, NativeID: restored, Digest: want,
	})
	must(err)
	must(os.WriteFile(filepath.Join(home, "replay.json"), raw, 0600))
}

type diskStore struct {
	fakeArchiveStore
	data      []byte
	downloads int
}

func (s *diskStore) Upload(_ context.Context, _ string, path string) error {
	data, err := os.ReadFile(path)
	s.data = data
	return err
}

func (s *diskStore) Download(_ context.Context, _ string, path string) error {
	s.downloads++
	return os.WriteFile(path, s.data, 0600)
}

func diskDigest(data []byte) string { return fmt.Sprintf("%x", sha256.Sum256(data)) }
