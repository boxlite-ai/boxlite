// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package proxy

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"net/http"
	"strconv"
	"sync"
	"time"

	commonerrors "github.com/boxlite-ai/common-go/pkg/errors"
)

const ownerOrganizationHeader = "X-BoxLite-Owner-Organization"
const activityLifetimeHeader = "X-BoxLite-Activity-Extends-Lifetime"

type boxBillingOwner struct {
	OrganizationID          string `json:"organizationId"`
	ActivityExtendsLifetime bool   `json:"activityExtendsLifetime"`
}

var errInsufficientBalance = &commonerrors.CustomError{StatusCode: http.StatusForbidden, Code: "insufficient_balance", Message: "Insufficient balance. Top up your organization to continue."}

var balanceAuthError = &tunnelAuthError{errInsufficientBalance.StatusCode, errInsufficientBalance.Message}

type ownerOrganizationKey struct{}

// The service-authenticated access or domain lookup supplies the Box owner.
func setBoxOwner(request *http.Request, owner boxBillingOwner) {
	*request = *request.WithContext(context.WithValue(request.Context(), ownerOrganizationKey{}, owner))
}

func boxOwner(ctx context.Context) boxBillingOwner {
	owner, _ := ctx.Value(ownerOrganizationKey{}).(boxBillingOwner)
	return owner
}

func (owner boxBillingOwner) activityHeaders() http.Header {
	headers := http.Header{}
	headers.Set(ownerOrganizationHeader, owner.OrganizationID)
	headers.Set(activityLifetimeHeader, strconv.FormatBool(owner.ActivityExtendsLifetime))
	return headers
}

type billingStream struct{ close func() }
type billingAdmission struct {
	mu      sync.RWMutex
	version string
	readAt  time.Time
	blocked map[string]bool
	streams map[string]map[*billingStream]struct{}
}

func (a *billingAdmission) snapshotStatus() map[string]any {
	a.mu.RLock()
	defer a.mu.RUnlock()
	if a.version == "" {
		return nil
	}
	return map[string]any{"version": a.version, "readAt": a.readAt}
}

func (a *billingAdmission) check(org string) error {
	a.mu.RLock()
	defer a.mu.RUnlock()
	if a.blocked[org] {
		return errInsufficientBalance
	}
	return nil
}

// Register and replace share the lock. A concurrent update either refuses
// the handshake here or finds and closes the stream it admitted.
func (a *billingAdmission) register(org string, closeStream func()) (func(), error) {
	a.mu.Lock()
	defer a.mu.Unlock()
	if a.blocked[org] {
		return nil, errInsufficientBalance
	}
	if a.streams == nil {
		a.streams = make(map[string]map[*billingStream]struct{})
	}
	if a.streams[org] == nil {
		a.streams[org] = make(map[*billingStream]struct{})
	}
	stream := &billingStream{close: closeStream}
	a.streams[org][stream] = struct{}{}
	return func() {
		a.mu.Lock()
		defer a.mu.Unlock()
		delete(a.streams[org], stream)
		if len(a.streams[org]) == 0 {
			delete(a.streams, org)
		}
	}, nil
}

func (a *billingAdmission) replace(version string, blocked map[string]bool) {
	a.mu.Lock()
	a.version, a.blocked, a.readAt = version, blocked, time.Now().UTC()
	var closing []*billingStream
	for org, streams := range a.streams {
		if !blocked[org] {
			continue
		}
		for stream := range streams {
			closing = append(closing, stream)
		}
		delete(a.streams, org)
	}
	a.mu.Unlock()
	for _, stream := range closing {
		stream.close()
	}
}

func (p *Proxy) refreshBilling(ctx context.Context) error {
	p.billing.mu.RLock()
	version := p.billing.version
	p.billing.mu.RUnlock()
	headers := http.Header{}
	if version != "" {
		headers.Set("If-None-Match", strconv.Quote(version))
	}
	res, err := p.serviceRequest(ctx, http.MethodGet, headers, "internal", "box-billing", "negative-organizations")
	if err != nil {
		return err
	}
	defer res.Body.Close()
	switch res.StatusCode {
	case http.StatusNotModified:
		if version == "" {
			return errors.New("billing returned 304 before the first snapshot")
		}
		p.billing.mu.Lock()
		p.billing.readAt = time.Now().UTC()
		p.billing.mu.Unlock()
		return nil
	case http.StatusOK:
	default:
		return fmt.Errorf("billing snapshot returned HTTP %d", res.StatusCode)
	}
	var snapshot struct {
		Version       string   `json:"version"`
		Organizations []string `json:"negativeOrganizationIds"`
	}
	if err := json.NewDecoder(res.Body).Decode(&snapshot); err != nil {
		return err
	}
	if snapshot.Version == "" || snapshot.Organizations == nil || res.Header.Get("ETag") != strconv.Quote(snapshot.Version) {
		return errors.New("invalid billing snapshot")
	}
	blocked := make(map[string]bool, len(snapshot.Organizations))
	for _, org := range snapshot.Organizations {
		if org == "" {
			return errors.New("invalid organization in billing snapshot")
		}
		blocked[org] = true
	}
	p.billing.replace(snapshot.Version, blocked)
	return nil
}

func (p *Proxy) pollBilling(ctx context.Context) {
	ticker := time.NewTicker(5 * time.Second)
	defer ticker.Stop()
	for {
		if err := p.refreshBilling(ctx); err != nil && ctx.Err() == nil {
			slog.WarnContext(ctx, "Billing snapshot refresh failed", "error", err)
		}
		select {
		case <-ctx.Done():
			return
		case <-ticker.C:
		}
	}
}

func billingRefusal(response *http.Response) bool {
	if response.StatusCode != http.StatusForbidden {
		return false
	}
	var body struct {
		Code string `json:"code"`
	}
	return json.NewDecoder(response.Body).Decode(&body) == nil && body.Code == errInsufficientBalance.Code
}

func writeBillingRefusal(w http.ResponseWriter, r *http.Request) {
	w.Header().Set("Content-Type", "application/json")
	w.Header().Set("X-BoxLite-Error-Code", errInsufficientBalance.Code)
	w.WriteHeader(http.StatusForbidden)
	_ = json.NewEncoder(w).Encode(commonerrors.ErrorResponse{
		StatusCode: http.StatusForbidden, Message: errInsufficientBalance.Message, Code: errInsufficientBalance.Code,
		Timestamp: time.Now(), Path: r.URL.Path, Method: r.Method,
	})
}
