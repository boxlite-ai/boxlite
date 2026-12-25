// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"context"
	"testing"
	"time"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
)

type observedRead func(context.Context) (*sdk.BoxInfo, error)

func (r observedRead) Info(ctx context.Context) (*sdk.BoxInfo, error) { return r(ctx) }

func TestStartupReadCancellation(t *testing.T) {
	for _, step := range []string{"before", "after"} {
		t.Run(step, func(t *testing.T) {
			base, cancel := context.WithCancel(t.Context())
			defer cancel()
			policy := &dto.OutboundNetworkPolicy{Mode: sdk.NetworkModeEnabled}
			ctx, obs := dto.ObserveStartup(base, policy)
			ctx = context.WithoutCancel(ctx)
			reads := 0
			info := &sdk.BoxInfo{ID: "native", State: sdk.StateStopped, Network: &sdk.NetworkInfo{Outbound: sdk.OutboundNetworkInfo{Mode: sdk.NetworkModeEnabled}}}
			read := observedRead(func(ctx context.Context) (*sdk.BoxInfo, error) {
				reads++
				if step == "before" || reads == 2 {
					cancel()
				}
				return info, nil
			})
			err := obs.Before(ctx, read)
			if step == "before" {
				if err == nil || reads != 1 {
					t.Fatalf("accepted cancelled preflight, reads=%d", reads)
				}
				return
			}
			if err != nil {
				t.Fatal(err)
			}
			info.StartedAt = time.Now()
			obs.After(ctx, read)
			if obs.Confirms(info) || reads != 2 {
				t.Fatalf("accepted cancelled observation, reads=%d", reads)
			}
		})
	}
}
