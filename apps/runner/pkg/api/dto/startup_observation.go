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
	budget    context.Context
	policy    *OutboundNetworkPolicy
	id        string
	prior     time.Time
	StartedAt time.Time
}
type observationKey struct{}

func ObserveStartup(ctx context.Context, p *OutboundNetworkPolicy) (context.Context, *StartupObservation) {
	o := &StartupObservation{policy: p, budget: ctx}
	return context.WithValue(ctx, observationKey{}, o), o
}

func StartupObservationFrom(ctx context.Context) *StartupObservation {
	o, _ := ctx.Value(observationKey{}).(*StartupObservation)
	return o
}

type startupReader interface {
	Info(context.Context) (*sdk.BoxInfo, error)
}

// ReadStartupInfo retries only the read. Native work can outlive the caller,
// so keep the target lease until it returns and discard late evidence.
func ReadStartupInfo(ctx context.Context, read func(context.Context) (*sdk.BoxInfo, error)) (*sdk.BoxInfo, error) {
	budget := ctx
	if observation := StartupObservationFrom(ctx); observation != nil {
		budget = observation.budget
	}
	for attempt := 0; ; attempt++ {
		if err := budget.Err(); err != nil {
			return nil, err
		}
		info, err := read(context.WithoutCancel(ctx))
		if budget.Err() != nil {
			return nil, budget.Err()
		}
		var native *sdk.Error
		if attempt != 0 || !errors.As(err, &native) || native.Code != sdk.ErrDatabase {
			return info, err
		}
		select {
		case <-budget.Done():
			return nil, budget.Err()
		case <-time.After(50 * time.Millisecond):
		}
	}
}

func (o *StartupObservation) Before(ctx context.Context, b startupReader) error {
	if o == nil {
		return nil
	}
	info, err := ReadStartupInfo(ctx, b.Info)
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
	info, err := ReadStartupInfo(ctx, b.Info)
	if err == nil && info != nil && info.ID == o.id && !info.StartedAt.Equal(o.prior) && (info.State == sdk.StateRunning || info.State == sdk.StateStopped) && o.policy.Matches(info.Network) {
		o.StartedAt = info.StartedAt
	}
}

func (o *StartupObservation) Confirms(info *sdk.BoxInfo) bool {
	return info != nil && o.id == info.ID && !o.StartedAt.IsZero() && o.StartedAt.Equal(info.StartedAt)
}
