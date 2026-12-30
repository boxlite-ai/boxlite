// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"crypto/hmac"
	"crypto/rand"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
)

const memoryGrowthAuthKeyFile = "memory-growth-auth.key"

func loadMemoryGrowthAuthKey(homeDir string) ([sha256.Size]byte, error) {
	var key [sha256.Size]byte
	path := filepath.Join(homeDir, memoryGrowthAuthKeyFile)

	file, err := os.OpenFile(path, os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0o600)
	if err == nil {
		if _, err := io.ReadFull(rand.Reader, key[:]); err != nil {
			file.Close()
			_ = os.Remove(path)
			return key, fmt.Errorf("generate Guest memory auth key: %w", err)
		}
		if _, err := file.Write(key[:]); err != nil {
			file.Close()
			_ = os.Remove(path)
			return key, fmt.Errorf("write Guest memory auth key: %w", err)
		}
		if err := file.Sync(); err != nil {
			file.Close()
			_ = os.Remove(path)
			return key, fmt.Errorf("sync Guest memory auth key: %w", err)
		}
		if err := file.Close(); err != nil {
			_ = os.Remove(path)
			return key, fmt.Errorf("close Guest memory auth key: %w", err)
		}
		return key, nil
	}
	if !errors.Is(err, os.ErrExist) {
		return key, fmt.Errorf("create Guest memory auth key: %w", err)
	}

	info, err := os.Lstat(path)
	if err != nil {
		return key, fmt.Errorf("inspect Guest memory auth key: %w", err)
	}
	if !info.Mode().IsRegular() || info.Mode()&os.ModeSymlink != 0 || info.Mode().Perm()&0o077 != 0 {
		return key, fmt.Errorf("Guest memory auth key must be a private regular file: %s", path)
	}
	data, err := os.ReadFile(path)
	if err != nil {
		return key, fmt.Errorf("read Guest memory auth key: %w", err)
	}
	if len(data) != len(key) {
		return key, fmt.Errorf("Guest memory auth key has invalid length: got %d, want %d", len(data), len(key))
	}
	copy(key[:], data)
	return key, nil
}

func memoryGrowthToken(key [sha256.Size]byte, boxID string) string {
	mac := hmac.New(sha256.New, key[:])
	_, _ = mac.Write([]byte("boxlite guest memory resize v1\x00"))
	_, _ = mac.Write([]byte(boxID))
	return hex.EncodeToString(mac.Sum(nil))
}

func verifyMemoryGrowthToken(key [sha256.Size]byte, boxID, token string) bool {
	provided, err := hex.DecodeString(token)
	if err != nil || len(provided) != sha256.Size {
		return false
	}
	expected, _ := hex.DecodeString(memoryGrowthToken(key, boxID))
	return hmac.Equal(provided, expected)
}
