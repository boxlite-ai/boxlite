// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package proxy

import (
	"context"
	"encoding/json"
	"net/http"
	"strconv"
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
