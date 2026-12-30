// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package checkpoint

import (
	"context"
	"errors"
	"path/filepath"
	"testing"

	"github.com/google/uuid"
)

func TestProxyBootResolvesOnlyTheClaimedOwner(t *testing.T) {
	ops := Operations{Root: filepath.Join(t.TempDir(), "operations")}
	owner := ProxyBoot{Box: "box", Runner: "runner", Epoch: uuid.NewString(), Attempt: uuid.NewString(), Native: "native"}
	lease, err := ops.Lock(context.Background(), owner.Box)
	if err != nil {
		t.Fatal(err)
	}
	defer lease.Close()
	if err := lease.ConfirmInstalledBoot(owner); err != nil {
		t.Fatal(err)
	}
	for _, invalid := range []string{"", uuid.Nil.String(), "invalid"} {
		bad := owner
		bad.Epoch = invalid
		if !errors.Is(lease.ClaimProxyBoot(bad), ErrProxyOwner) {
			t.Fatal("invalid epoch acquired a boot")
		}
	}
	for range 2 {
		if err := lease.ClaimProxyBoot(owner); err != nil {
			t.Fatal(err)
		}
	}
	if _, err := lease.ProxyBootFor(owner.Box, "other", owner.Epoch, owner.Attempt); !errors.Is(err, ErrProxyOwner) {
		t.Fatal("wrong runner acquired a native ID")
	}
	got, err := lease.ProxyBootFor(owner.Box, owner.Runner, owner.Epoch, owner.Attempt)
	if err != nil || got != owner {
		t.Fatalf("lost boot identity: %+v, %v", got, err)
	}
	for range 2 {
		if err := lease.ConfirmInstalledBoot(got); err != nil {
			t.Fatal(err)
		}
	}
	if !errors.Is(lease.ClaimProxyBoot(owner), ErrProxyOwner) {
		t.Fatal("started boot admitted again")
	}
}

func TestProxyRetirementResumesUnderTargetLease(t *testing.T) {
	ops := Operations{Root: filepath.Join(t.TempDir(), "operations")}
	owner := ProxyBoot{Box: "box", Runner: "runner", Epoch: uuid.NewString(), Attempt: uuid.NewString(), Native: "native"}
	acquire := func() *TargetLease {
		l, err := ops.Lock(context.Background(), owner.Box)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { _ = l.Close() })
		return l
	}
	l := acquire()
	if err := l.ClaimProxyBoot(owner); err != nil {
		t.Fatal(err)
	}
	removed, volumes := 0, 0
	remove := func(id string) error {
		if id != owner.Native {
			t.Fatalf("wrong native ID: %s", id)
		}
		removed++
		return nil
	}
	interrupted := errors.New("interrupted volume cleanup")
	cleanup := func() error {
		volumes++
		if volumes == 1 {
			return interrupted
		}
		return nil
	}
	stale := owner
	stale.Epoch = uuid.NewString()
	if !errors.Is(l.ConfirmInstalledBoot(stale), ErrProxyOwner) {
		t.Fatal("another boot settled an outstanding claim")
	}
	if !errors.Is(l.RetireProxyBoot(stale, remove, cleanup), ErrProxyOwner) {
		t.Fatal("wrong boot allowed")
	}
	if err := l.RetireProxyBoot(owner, remove, cleanup); !errors.Is(err, interrupted) {
		t.Fatal(err)
	}
	l.Close()
	l = acquire()
	next := owner
	next.Epoch, next.Attempt = uuid.NewString(), uuid.NewString()
	if !errors.Is(l.ClaimProxyBoot(next), ErrProxyOwner) {
		t.Fatal("replaced unfinished cleanup")
	}
	if err := l.RetireProxyBoot(owner, remove, cleanup); err != nil {
		t.Fatal(err)
	}
	l.Close()
	l = acquire()
	if err := l.RetireProxyBoot(owner, remove, cleanup); err != nil {
		t.Fatal(err)
	}
	if !errors.Is(l.ClaimProxyBoot(owner), ErrProxyOwner) {
		t.Fatal("retired boot authorized")
	}
	if err := l.ClaimProxyBoot(next); err != nil {
		t.Fatal(err)
	}
	if !errors.Is(l.RetireProxyBoot(owner, remove, cleanup), ErrProxyOwner) {
		t.Fatal("retired a successor")
	}
	if err := l.CommitProxyBoot(next); err != nil {
		t.Fatal(err)
	}
	if !errors.Is(l.RetireProxyBoot(next, remove, cleanup), ErrProxyOwner) {
		t.Fatal("committed boot cleaned up")
	}
	if removed != 1 || volumes != 2 {
		t.Fatalf("cleanup calls: native=%d volumes=%d", removed, volumes)
	}
}
