// Copyright 2025 BoxLite AI (originally Daytona Platforms Inc.
// Modified by BoxLite AI, 2025-2026
// SPDX-License-Identifier: AGPL-3.0

package common

import (
	"errors"
	"net/http"
	"strings"
	"time"

	sdkboxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/internal/util"
	"github.com/containerd/errdefs"
	"github.com/gin-gonic/gin"

	common_errors "github.com/boxlite-ai/common-go/pkg/errors"
)

func HandlePossibleDockerError(ctx *gin.Context, err error) common_errors.ErrorResponse {
	message := err.Error()
	status, code := http.StatusInternalServerError, "internal"
	var runtimeErr *sdkboxlite.Error
	hasRuntimeErr := errors.As(err, &runtimeErr)
	switch {
	case errors.Is(err, sdkboxlite.ErrRuntimeClosed):
		status, code = http.StatusServiceUnavailable, "upstream_unavailable"
	case hasRuntimeErr && runtimeErr.Code == sdkboxlite.ErrEngine:
		status, code = http.StatusServiceUnavailable, CodeEngineUnavailable
	case sdkboxlite.IsInvalidState(err), sdkboxlite.IsStopped(err), errdefs.IsConflict(err):
		status, code = http.StatusConflict, CodeInvalidState
		message = "conflict: " + message
	case sdkboxlite.IsInvalidArgument(err), errdefs.IsInvalidArgument(err):
		status, code = http.StatusBadRequest, CodeInvalidArgument
		message = "bad request: " + message
	case errdefs.IsNotImplemented(err):
		status, code = http.StatusNotImplemented, "unsupported"
	case sdkboxlite.IsNotFound(err), errdefs.IsNotFound(err):
		status, code = http.StatusNotFound, "not_found"
		message = "not found: " + message
	case errdefs.IsUnauthorized(err), !hasRuntimeErr && strings.Contains(message, "unauthorized"):
		status, code = http.StatusUnauthorized, "unauthenticated"
		message = "unauthorized: " + message
	case errdefs.IsInternal(err) && strings.Contains(message, "unable to find user"):
		status, code = http.StatusBadRequest, CodeInvalidArgument
		message = util.ExtractErrorPart(message)
	}

	return common_errors.ErrorResponse{
		StatusCode: status,
		Message:    message,
		Code:       code,
		Timestamp:  time.Now(),
		Path:       ctx.Request.URL.Path,
		Method:     ctx.Request.Method,
	}
}
