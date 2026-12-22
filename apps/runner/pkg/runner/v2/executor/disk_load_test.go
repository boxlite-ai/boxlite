// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package executor

import (
	"context"
	"io"
	"log/slog"
	"testing"
	"time"

	apiclient "github.com/boxlite-ai/boxlite/libs/api-client-go"
	"github.com/boxlite-ai/runner/internal/diskload"
)

func TestCreateBoxTriggersDataDiskLoadWithoutWaiting(t *testing.T) {
	const duration = 100 * time.Millisecond
	raw := `{"id":"disk"}`
	load := diskload.New(diskload.Config{
		Dir:       t.TempDir(),
		Logger:    slog.New(slog.NewTextHandler(io.Discard, nil)),
		Duration:  duration,
		BlockSize: 64 << 10,
		Writers:   2,
		Region:    4 << 20,
	})
	e := &Executor{backend: &memoryBackend{}, diskLoad: load}
	if err := load.Init(t.Context()); err != nil {
		t.Fatal(err)
	}

	start := time.Now()
	if _, err := e.createBox(context.Background(), &apiclient.Job{Payload: &raw}); err != nil {
		t.Fatalf("create must reach the backend: %v", err)
	}
	if elapsed := time.Since(start); elapsed >= duration {
		t.Fatalf("create waited %v for the burst to finish", elapsed)
	}

	result := load.Wait()
	if result.Err != nil || result.Bytes == 0 {
		t.Fatalf("CREATE_BOX did not run a data disk burst: %+v", result)
	}
}
