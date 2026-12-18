// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package runtimelogs

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"strings"
	"sync"
	"time"
)

// CustomerOtelConfig mirrors apps/api's decrypted organization OTel forwarding config.
type CustomerOtelConfig struct {
	Endpoint string            `json:"endpoint"`
	Headers  map[string]string `json:"headers,omitempty"`
}

// AuthResult is the authoritative control-plane authorization for one (runner, box, epoch).
type AuthResult struct {
	OrganizationID  string              `json:"organizationId"`
	BoxID           string              `json:"boxId"`
	RunnerID        string              `json:"runnerId"`
	Epoch           uint32              `json:"epoch"`
	MainLogsEnabled bool                `json:"mainLogsEnabled"`
	ExecLogsEnabled bool                `json:"execLogsEnabled"`
	OtelConfig      *CustomerOtelConfig `json:"otelConfig,omitempty"`
}

// AuthError carries an explicit HTTP status code to return to the Runner (401/403/404/409/503).
type AuthError struct {
	StatusCode int
	Message    string
}

func (e *AuthError) Error() string {
	return fmt.Sprintf("auth status %d: %s", e.StatusCode, e.Message)
}

// Authorizer verifies (runnerToken, boxID, epoch) against the control plane.
type Authorizer interface {
	Authorize(ctx context.Context, runnerToken, boxID string, epoch uint32) (*AuthResult, error)
}

type cacheEntry struct {
	result    *AuthResult
	expiresAt time.Time
}

// APIAuthorizer calls POST /internal/runtime-logs/authorize and caches positive decisions briefly.
type APIAuthorizer struct {
	endpoint string
	apiKey   string
	cacheTTL time.Duration
	client   *http.Client

	mu    sync.RWMutex
	cache map[string]cacheEntry
}

func NewAPIAuthorizer(apiURL, apiKey string, cacheTTL time.Duration, client *http.Client) *APIAuthorizer {
	if cacheTTL <= 0 {
		cacheTTL = 45 * time.Second
	}
	if client == nil {
		client = &http.Client{
			Timeout: 5 * time.Second,
			CheckRedirect: func(_ *http.Request, _ []*http.Request) error {
				return http.ErrUseLastResponse
			},
		}
	}
	base := strings.TrimRight(apiURL, "/")
	return &APIAuthorizer{
		endpoint: base + "/internal/runtime-logs/authorize",
		apiKey:   apiKey,
		cacheTTL: cacheTTL,
		client:   client,
		cache:    make(map[string]cacheEntry),
	}
}

func authCacheKey(runnerToken, boxID string, epoch uint32) string {
	sum := sha256.Sum256([]byte(runnerToken))
	return fmt.Sprintf("%s:%s:%d", hex.EncodeToString(sum[:16]), boxID, epoch)
}

func (a *APIAuthorizer) Authorize(ctx context.Context, runnerToken, boxID string, epoch uint32) (*AuthResult, error) {
	if runnerToken == "" {
		return nil, &AuthError{StatusCode: http.StatusUnauthorized, Message: "missing runner token"}
	}
	if boxID == "" || epoch == 0 {
		return nil, &AuthError{StatusCode: http.StatusBadRequest, Message: "missing box id or epoch"}
	}

	key := authCacheKey(runnerToken, boxID, epoch)
	now := time.Now()
	a.mu.RLock()
	if entry, ok := a.cache[key]; ok && now.Before(entry.expiresAt) {
		a.mu.RUnlock()
		return entry.result, nil
	}
	a.mu.RUnlock()

	bodyBytes, err := json.Marshal(map[string]any{
		"runnerToken": runnerToken,
		"boxId":       boxID,
		"epoch":       epoch,
	})
	if err != nil {
		return nil, &AuthError{StatusCode: http.StatusInternalServerError, Message: "encode auth request failed"}
	}

	req, err := http.NewRequestWithContext(ctx, http.MethodPost, a.endpoint, bytes.NewReader(bodyBytes))
	if err != nil {
		return nil, &AuthError{StatusCode: http.StatusInternalServerError, Message: "build auth request failed"}
	}
	req.Header.Set("Content-Type", "application/json")
	if a.apiKey != "" {
		req.Header.Set("Authorization", "Bearer "+a.apiKey)
	}

	resp, err := a.client.Do(req)
	if err != nil {
		if errors.Is(err, context.Canceled) {
			return nil, err
		}
		return nil, &AuthError{StatusCode: http.StatusServiceUnavailable, Message: "control plane unavailable"}
	}
	defer func() {
		_, _ = io.Copy(io.Discard, io.LimitReader(resp.Body, 4096))
		_ = resp.Body.Close()
	}()

	switch resp.StatusCode {
	case http.StatusOK:
		var res AuthResult
		if err := json.NewDecoder(io.LimitReader(resp.Body, 64*1024)).Decode(&res); err != nil {
			return nil, &AuthError{StatusCode: http.StatusServiceUnavailable, Message: "invalid control plane response"}
		}
		if res.OrganizationID == "" || (!res.MainLogsEnabled && !res.ExecLogsEnabled) {
			return nil, &AuthError{StatusCode: http.StatusForbidden, Message: "runtime logs disabled"}
		}
		a.mu.Lock()
		if len(a.cache) > 10_000 {
			// Bound cache memory by sweeping expired entries or resetting.
			for k, v := range a.cache {
				if now.After(v.expiresAt) {
					delete(a.cache, k)
				}
			}
			if len(a.cache) > 10_000 {
				clear(a.cache)
			}
		}
		a.cache[key] = cacheEntry{result: &res, expiresAt: now.Add(a.cacheTTL)}
		a.mu.Unlock()
		return &res, nil
	case http.StatusUnauthorized:
		return nil, &AuthError{StatusCode: http.StatusUnauthorized, Message: "invalid runner token"}
	case http.StatusForbidden:
		return nil, &AuthError{StatusCode: http.StatusForbidden, Message: "unauthorized runner or runtime logs disabled"}
	case http.StatusNotFound:
		return nil, &AuthError{StatusCode: http.StatusForbidden, Message: "unknown box"}
	case http.StatusConflict:
		return nil, &AuthError{StatusCode: http.StatusConflict, Message: "stale or invalid epoch"}
	default:
		return nil, &AuthError{StatusCode: http.StatusServiceUnavailable, Message: "control plane error"}
	}
}
