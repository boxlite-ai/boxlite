// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package sshusage

import (
	"context"
	"testing"
	"time"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/common-go/pkg/featureusage"
)

type idleGuest struct {
	box        boxlite.BoxInfo
	operations chan string
}

func (g idleGuest) WatchSSHUsage(ctx context.Context, _ string, _ func(*boxlite.SSHUsageBatch)) error {
	g.operations <- "subscription"
	<-ctx.Done()
	return ctx.Err()
}

func TestSSHUsageIdleGuestUsesOneSubscription(t *testing.T) {
	guest := idleGuest{box: boxlite.BoxInfo{ID: "native", Name: "CloudBox1234", Running: true}, operations: make(chan string, 4)}
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	c := New(ctx, guest, func(featureusage.Event) bool { t.Error("unexpected evidence from idle guest"); return false }, logger())
	defer c.Close()
	c.Reconcile([]boxlite.BoxInfo{guest.box})
	c.Reconcile([]boxlite.BoxInfo{guest.box})
	select {
	case op := <-guest.operations:
		if op != "subscription" {
			t.Fatalf("idle guest received %s, want one subscription", op)
		}
	case <-time.After(time.Second):
		t.Fatal("idle guest never subscribed")
	}
}
