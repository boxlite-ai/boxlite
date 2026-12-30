// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package services

import (
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"log/slog"
	"os"
	"path/filepath"
	"sync"
)

const resizeMismatchLimit = 3

// A count at the limit is permanent. Only those entries survive a restart.
type resizeGuard struct {
	mu   sync.RWMutex
	runs map[[sha256.Size]byte]int
	dir  string
	log  *slog.Logger
}

func newResizeGuard(dir string, log *slog.Logger) *resizeGuard {
	return &resizeGuard{dir: dir, log: log, runs: make(map[[sha256.Size]byte]int)}
}

// Restore before starting workers. A marker's name is the entire record,
// so neither a partial write nor a path separator in a Box ID can change it.
func (g *resizeGuard) restore() error {
	if err := os.MkdirAll(g.dir, 0o700); err != nil {
		return err
	}
	entries, err := os.ReadDir(g.dir)
	if err != nil {
		return err
	}
	for _, entry := range entries {
		key, err := hex.DecodeString(entry.Name())
		if err == nil && len(key) == sha256.Size {
			g.runs[[sha256.Size]byte(key)] = resizeMismatchLimit
		}
	}
	return nil
}

func (g *resizeGuard) Blocked(boxID string) bool {
	key := sha256.Sum256([]byte(boxID))
	g.mu.RLock()
	defer g.mu.RUnlock()
	return g.runs[key] >= resizeMismatchLimit
}

// Each original request counts even when the VMM applied a merged target.
// A matching audit clears a partial run but cannot revoke a permanent block.
func (g *resizeGuard) recordAudit(boxID string, mismatches int) bool {
	key := sha256.Sum256([]byte(boxID))
	g.mu.Lock()
	if g.runs[key] >= resizeMismatchLimit {
		g.mu.Unlock()
		return false
	}
	if mismatches == 0 {
		delete(g.runs, key)
		g.mu.Unlock()
		return false
	}
	g.runs[key] += mismatches
	blocked := g.runs[key] >= resizeMismatchLimit
	g.mu.Unlock()

	// Publish the block before disk I/O. Other Boxes need no filesystem access.
	if blocked && g.dir != "" {
		if err := g.persist(key); err != nil {
			g.log.Error("Failed to persist automatic resize blacklist entry", "boxId", boxID, "error", err)
		}
	}
	return blocked
}

func (g *resizeGuard) persist(key [sha256.Size]byte) error {
	path := filepath.Join(g.dir, hex.EncodeToString(key[:]))
	file, err := os.OpenFile(path, os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0o600)
	if errors.Is(err, os.ErrExist) {
		return nil
	}
	if err != nil {
		return err
	}
	if err := file.Close(); err != nil {
		return err
	}
	dir, err := os.Open(g.dir)
	if err != nil {
		return err
	}
	defer dir.Close()
	return dir.Sync()
}
