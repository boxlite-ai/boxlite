//go:build boxlite_dev

// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package controllers

import (
	"context"
	"errors"
	"testing"
	"time"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/boxlite"
)

// A real exec leaves both lifecycle lines: one when the SDK accepts it and
// one when it ends, carrying the exit code the runtime reported and, when
// the runner ended it, who did.
func TestIntegrationExecLifecycleLogs(t *testing.T) {
	logs := captureAttachLogs(t)
	ctx := context.Background()
	runtime, err := sdk.NewRuntime(sdk.WithHomeDir(t.TempDir()))
	if err != nil {
		var runtimeErr *sdk.Error
		if errors.As(err, &runtimeErr) && runtimeErr.Code == sdk.ErrUnsupported {
			t.Skipf("virtualization prerequisite unavailable: %v", err)
		}
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = runtime.Close() })
	box, err := runtime.Create(ctx, "alpine:latest",
		sdk.WithName("e2e-exec-lifecycle"), sdk.WithCPUs(1), sdk.WithMemory(512), sdk.WithAutoRemove(false))
	if err != nil {
		var createErr *sdk.Error
		if errors.As(err, &createErr) && (createErr.Code == sdk.ErrStorage || createErr.Code == sdk.ErrImage || createErr.Code == sdk.ErrNetwork) {
			t.Skipf("image prerequisite unavailable: %v", err)
		}
		t.Fatal(err)
	}
	t.Cleanup(func() {
		_ = runtime.ForceRemove(context.Background(), box.ID())
		_ = box.Close()
	})
	if err := box.Start(ctx); err != nil {
		var startErr *sdk.Error
		if errors.As(err, &startErr) && (startErr.Code == sdk.ErrStorage || startErr.Code == sdk.ErrImage || startErr.Code == sdk.ErrNetwork) {
			t.Skipf("boot prerequisite unavailable: %v", err)
		}
		t.Fatal(err)
	}

	manager := withFreshExecManager(t)
	t.Cleanup(manager.Stop)

	exited, err := manager.Start(ctx, box, box.Name(), boxlite.StartOptions{Command: "sh", Args: []string{"-c", "exit 7"}})
	if err != nil {
		t.Fatal(err)
	}
	exitedExec, ok := manager.Get(exited)
	if !ok {
		t.Fatalf("started exec %s is not registered", exited)
	}

	killed, err := manager.Start(ctx, box, box.Name(), boxlite.StartOptions{Command: "sleep", Args: []string{"300"}})
	if err != nil {
		t.Fatal(err)
	}
	killedExec, ok := manager.Get(killed)
	if !ok {
		t.Fatalf("started exec %s is not registered", killed)
	}
	if err := manager.Kill(killed); err != nil {
		t.Fatal(err)
	}

	for _, exec := range []*boxlite.ManagedExec{exitedExec, killedExec} {
		select {
		case <-exec.Done:
		case <-time.After(60 * time.Second):
			t.Fatalf("exec %s did not end", exec.ID)
		}
	}

	for _, exec := range []*boxlite.ManagedExec{exitedExec, killedExec} {
		id := exec.ID
		assertLogHas(t, logs, []string{"boxlite exec accepted", `"execId":"` + id + `"`},
			[]string{`"level":"INFO"`, `"boxId":"e2e-exec-lifecycle"`, `"tty":false`, `"timeoutMs":0`},
			"exit 7", "sleep")
		assertLogHas(t, logs, []string{"boxlite exec finished", `"execId":"` + id + `"`},
			[]string{`"exitCode":`, `"durationMs":`}, `"recovered"`, `"error":`)
	}
	assertLogHas(t, logs, []string{"boxlite exec finished", `"execId":"` + exited + `"`},
		[]string{`"exitCode":7`}, `"termination"`)
	assertLogHas(t, logs, []string{"boxlite exec finished", `"execId":"` + killed + `"`},
		[]string{`"termination":"client_kill"`})
}
