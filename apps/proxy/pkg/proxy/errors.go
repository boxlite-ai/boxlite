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
	case http.StatusBadRequest:
		code = "invalid_argument"
	case http.StatusUnauthorized:
		code = "unauthenticated"
	case http.StatusForbidden:
		code = "permission_denied"
	case http.StatusNotFound:
		code = "not_found"
	case http.StatusInternalServerError:
		code = "internal"
	case http.StatusGatewayTimeout:
		code = "timeout"
	case http.StatusBadGateway, http.StatusServiceUnavailable:
		code = "upstream_unavailable"
	}
	return &common_errors.CustomError{StatusCode: status, Message: message, Code: code}
}

func dependencyFailure(err error, status int, message string) *common_errors.CustomError {
	var networkErr net.Error
	if errors.As(err, &networkErr) && networkErr.Timeout() {
		status = http.StatusGatewayTimeout
	}
	return proxyFailure(status, message)
}

func readAPIError(response *http.Response) common_errors.ErrorResponse {
	var body common_errors.ErrorResponse
	if err := json.NewDecoder(io.LimitReader(response.Body, 4096)).Decode(&body); err != nil {
		return common_errors.ErrorResponse{}
	}
	return body
}

// Preview endpoints report Box failures in the API response body. The HTTP
// status still distinguishes a temporary dependency outage from a bad gateway.
func classifyPreviewAPIError(status int, body common_errors.ErrorResponse) *common_errors.CustomError {
	var clientStatus int
	switch body.Code {
	case "engine_unavailable", "database_error":
		clientStatus = http.StatusServiceUnavailable
	case "internal", "config_error":
		clientStatus = http.StatusInternalServerError
	case "upstream_unavailable":
		clientStatus = http.StatusBadGateway
		if status == http.StatusServiceUnavailable {
			clientStatus = status
		}
	case "permission_denied":
		clientStatus = http.StatusForbidden
	case "invalid_state", "stopped":
		clientStatus = http.StatusConflict
	case "not_found":
		clientStatus = http.StatusNotFound
	case "invalid_argument":
		clientStatus = http.StatusBadRequest
	case "resource_exhausted":
		clientStatus = http.StatusTooManyRequests
	case "image_pull_failed":
		clientStatus = http.StatusUnprocessableEntity
	case "timeout":
		clientStatus = http.StatusGatewayTimeout
	default:
		return nil
	}
	if body.Message == "" {
		body.Message = http.StatusText(clientStatus)
	}
	return &common_errors.CustomError{StatusCode: clientStatus, Message: body.Message, Code: body.Code, BoxID: body.BoxID}
}

func proxyCredentialRejected(status int, body common_errors.ErrorResponse) bool {
	// ProxyGuard and organization suspension both use 403/permission_denied.
	return status == http.StatusUnauthorized || status == http.StatusForbidden &&
		(body.Code == "" || body.Code == "unauthenticated" || body.Message == "Proxy credentials required")
}
