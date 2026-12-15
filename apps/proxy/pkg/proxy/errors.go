// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package proxy

import (
	"encoding/json"
	"errors"
	"io"
	"net"
	"net/http"

	common_errors "github.com/boxlite-ai/common-go/pkg/errors"
)

func proxyFailure(status int, message string) *common_errors.CustomError {
	var code string
	switch status {
	case http.StatusBadRequest, http.StatusUnprocessableEntity:
		code = "invalid_argument"
	case http.StatusUnauthorized:
		code = "unauthenticated"
	case http.StatusForbidden:
		code = "permission_denied"
	case http.StatusNotFound:
		code = "not_found"
	case http.StatusConflict:
		code = "invalid_state"
	case http.StatusTooManyRequests:
		code = "resource_exhausted"
	case http.StatusInternalServerError:
		code = "internal"
	case http.StatusRequestTimeout, http.StatusGatewayTimeout:
		code = "timeout"
	case http.StatusBadGateway, http.StatusServiceUnavailable:
		code = "upstream_unavailable"
	}
	return &common_errors.CustomError{StatusCode: status, Message: message, Code: code}
}

// timedOut reports whether a failed request ended on a deadline rather than on
// a refusal or a broken connection.
func timedOut(err error) bool {
	var networkErr net.Error
	return errors.As(err, &networkErr) && networkErr.Timeout()
}

func dependencyFailure(err error, status int, message string) *common_errors.CustomError {
	if timedOut(err) {
		status = http.StatusGatewayTimeout
	}
	return proxyFailure(status, message)
}

// apiErrorReadLimit bounds the bytes read from an API error body. A Box failure
// carries the reason its Runner recorded, which can be long; a body past the
// limit is classified by its HTTP status alone.
const apiErrorReadLimit = 64 << 10

func readAPIError(response *http.Response) common_errors.ErrorResponse {
	var body common_errors.ErrorResponse
	raw, err := io.ReadAll(io.LimitReader(response.Body, apiErrorReadLimit))
	if err != nil || json.Unmarshal(raw, &body) != nil {
		return common_errors.ErrorResponse{}
	}
	return body
}

var previewAPIErrorStatus = map[string]int{
	"engine_unavailable":   http.StatusServiceUnavailable,
	"database_error":       http.StatusServiceUnavailable,
	"internal":             http.StatusInternalServerError,
	"config_error":         http.StatusInternalServerError,
	"upstream_unavailable": http.StatusBadGateway,
	"permission_denied":    http.StatusForbidden,
	"invalid_state":        http.StatusConflict,
	"stopped":              http.StatusConflict,
	"not_found":            http.StatusNotFound,
	"invalid_argument":     http.StatusBadRequest,
	"resource_exhausted":   http.StatusTooManyRequests,
	"image_pull_failed":    http.StatusUnprocessableEntity,
	"timeout":              http.StatusGatewayTimeout,
}

// Preview endpoints report Box failures in the API response body. The HTTP
// status still distinguishes a temporary dependency outage from a bad gateway.
func classifyPreviewAPIError(status int, body common_errors.ErrorResponse, retryAfter string) *common_errors.CustomError {
	clientStatus, ok := previewAPIErrorStatus[body.Code]
	if !ok {
		return nil
	}
	if (body.Code == "upstream_unavailable" && status == http.StatusServiceUnavailable) ||
		(body.Code == "timeout" && status == http.StatusRequestTimeout) {
		clientStatus = status
	}
	if body.Message == "" {
		body.Message = http.StatusText(clientStatus)
	}
	return &common_errors.CustomError{
		StatusCode:  clientStatus,
		Message:     body.Message,
		Code:        body.Code,
		BoxID:       body.BoxID,
		JobStatus:   body.JobStatus,
		RetryAfter:  retryAfter,
		Recoverable: body.Recoverable,
		Progress:    body.Progress,
	}
}

func proxyCredentialRejected(status int, body common_errors.ErrorResponse) bool {
	// ProxyGuard and organization suspension both use 403/permission_denied.
	return status == http.StatusUnauthorized || status == http.StatusForbidden &&
		(body.Code == "" || body.Code == "unauthenticated" || body.Message == "Proxy credentials required")
}

// Both preview checks cache definitive 4xx refusals. A timeout or rate limit
// leaves the next request free to consult the API again.
func cacheableRefusal(status int) bool {
	return status >= 400 && status < 500 && status != http.StatusRequestTimeout && status != http.StatusTooManyRequests
}
