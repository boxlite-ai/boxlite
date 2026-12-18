// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package controllers

import (
	"errors"
	"testing"

	"github.com/boxlite-ai/runner/internal/metrics"
	"github.com/boxlite-ai/runner/pkg/models"
)

func TestRunnerInfoIncludesOnlyFailingServiceReasons(t *testing.T) {
	info := runnerInfoResponse(&metrics.Metrics{StartedBoxCount: 2}, []models.RunnerServiceInfo{
		{ServiceName: "runtime", Healthy: true},
		{ServiceName: "storage", Err: errors.New("disk unavailable")},
	})
	if len(info.ServiceHealth) != 2 || info.Metrics.CurrentStartedBoxes != 2 {
		t.Fatalf("unexpected health summary: %+v", info)
	}
	ok, failed := info.ServiceHealth[0], info.ServiceHealth[1]
	if !ok.Healthy || ok.ErrorReason != nil || ok.ServiceName != "runtime" {
		t.Fatalf("healthy service: %+v", ok)
	}
	if failed.Healthy || failed.ErrorReason == nil || *failed.ErrorReason != "disk unavailable" || failed.ServiceName != "storage" {
		t.Fatalf("failed service: %+v", failed)
	}
}
