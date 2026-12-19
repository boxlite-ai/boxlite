// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package dto

import (
	"context"
	"errors"
	"time"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
)

// StartupObservation lives only for the synchronous backend call. Both
// observations run under the native target lease, before another start or
// replacement can change the target. An early guest exit preserves StartedAt.
type StartupObservation struct {
	policy    *OutboundNetworkPolicy
	id        string
	prior     time.Time
	StartedAt time.Time
}
type observationKey struct{}

func ObserveStartup(ctx context.Context, p *OutboundNetworkPolicy) (context.Context, *StartupObservation) {
	o := &StartupObservation{policy: p}
	return context.WithValue(ctx, observationKey{}, o), o
}

func StartupObservationFrom(ctx context.Context) *StartupObservation {
	o, _ := ctx.Value(observationKey{}).(*StartupObservation)
	return o
}

type startupReader interface {
	Info(context.Context) (*sdk.BoxInfo, error)
}

func (o *StartupObservation) Before(ctx context.Context, b startupReader) error {
	if o == nil {
		return nil
	}
	info, err := b.Info(ctx)
	if err != nil || info == nil || info.ID == "" || info.State == sdk.StateRunning || !o.policy.Matches(info.Network) {
		return errors.New("cannot confirm startup target")
	}
	o.id, o.prior = info.ID, info.StartedAt
	return nil
}

func (o *StartupObservation) After(ctx context.Context, b startupReader) {
	if o == nil {
		return
	}
	info, err := b.Info(ctx)
	if err == nil && info != nil && info.ID == o.id && !info.StartedAt.Equal(o.prior) && (info.State == sdk.StateRunning || info.State == sdk.StateStopped) && o.policy.Matches(info.Network) {
		o.StartedAt = info.StartedAt
	}
}

func (o *StartupObservation) Confirms(info *sdk.BoxInfo) bool {
	return info != nil && o.id == info.ID && !o.StartedAt.IsZero() && o.StartedAt.Equal(info.StartedAt)
}
