// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package runner

import (
	"log/slog"
	"testing"

	blclient "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/boxlite-ai/runner/pkg/services"
)

func TestGetInstanceRejectsReconfiguration(t *testing.T) {
	previous := runner
	runner = nil
	t.Cleanup(func() { runner = previous })
	if got, err := GetInstance(nil); err == nil || got != nil {
		t.Fatalf("uninitialized lookup = %v, %v", got, err)
	}
	service := &services.BoxService{}
	first, err := GetInstance(&RunnerInstanceConfig{BoxService: service, Logger: slog.New(slog.DiscardHandler)})
	if err != nil || first.BoxService != service || first.Logger == nil || first.Logger.Enabled(t.Context(), slog.LevelError) {
		t.Fatalf("initialization = %v, %v", first, err)
	}
	if got, err := GetInstance(&RunnerInstanceConfig{}); err == nil || got != nil {
		t.Fatalf("second initialization = %v, %v", got, err)
	}
	if got, err := GetInstance(nil); err != nil || got != first {
		t.Fatalf("lookup after rejected initialization = %p, %v; want %p", got, err, first)
	}
}

func TestInspectRunnerServicesTracksRuntimeHealth(t *testing.T) {
	client, err := blclient.NewClient(t.Context(), blclient.ClientConfig{HomeDir: t.TempDir()})
	if err != nil {
		t.Fatal(err)
	}
	r := Runner{Boxlite: client, Logger: slog.New(slog.DiscardHandler)}
	info := r.InspectRunnerServices(t.Context())
	if err := client.Close(); err != nil {
		t.Fatal(err)
	}
	if len(info) != 1 || info[0].ServiceName != "boxlite" || !info[0].Healthy || info[0].Err != nil {
		t.Fatalf("live runtime: %+v", info)
	}
	info = r.InspectRunnerServices(t.Context())
	if len(info) != 1 || info[0].ServiceName != "boxlite" || info[0].Healthy || info[0].Err == nil {
		t.Fatalf("closed runtime: %+v", info)
	}
}
