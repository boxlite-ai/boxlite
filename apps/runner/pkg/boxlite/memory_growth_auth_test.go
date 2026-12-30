// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"os"
	"testing"
)

func TestMemoryGrowthAuthKeyPersistsAndTokensAreBoxBound(t *testing.T) {
	home := t.TempDir()
	firstKey, err := loadMemoryGrowthAuthKey(home)
	if err != nil {
		t.Fatal(err)
	}
	secondKey, err := loadMemoryGrowthAuthKey(home)
	if err != nil {
		t.Fatal(err)
	}
	if firstKey != secondKey {
		t.Fatal("memory resize auth key changed across Runner startup")
	}

	boxToken := memoryGrowthToken(firstKey, "box-1")
	if !verifyMemoryGrowthToken(secondKey, "box-1", boxToken) {
		t.Fatal("valid Box token was rejected after loading the persisted key")
	}
	if verifyMemoryGrowthToken(secondKey, "box-2", boxToken) {
		t.Fatal("Box token authenticated a different Box ID")
	}
	if verifyMemoryGrowthToken(secondKey, "box-1", boxToken[:len(boxToken)-2]) {
		t.Fatal("truncated Box token was accepted")
	}

	info, err := os.Stat(home + string(os.PathSeparator) + memoryGrowthAuthKeyFile)
	if err != nil {
		t.Fatal(err)
	}
	if info.Mode().Perm() != 0o600 {
		t.Fatalf("auth key permissions = %o, want 600", info.Mode().Perm())
	}
}

func TestMemoryGrowthConcurrentKeyPublication(t *testing.T) {
	home := t.TempDir()
	const readers = 16
	results := make(chan [32]byte, readers)
	start := make(chan struct{})
	for range readers {
		go func() {
			<-start
			key, err := loadMemoryGrowthAuthKey(home)
			if err != nil {
				t.Errorf("load key: %v", err)
			}
			results <- key
		}()
	}
	close(start)
	first := <-results
	for range readers - 1 {
		if key := <-results; key != first {
			t.Fatal("concurrent Runners observed different keys")
		}
	}
}
