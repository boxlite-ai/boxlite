// Copyright 2025 BoxLite AI (originally Daytona Platforms Inc.
// Modified by BoxLite AI, 2025-2026
// SPDX-License-Identifier: AGPL-3.0

package common

import (
	"errors"
	"fmt"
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
	if errors.Is(err, sdkboxlite.ErrRuntimeClosed) {
		return common_errors.ErrorResponse{
			StatusCode: http.StatusServiceUnavailable,
			Message:    err.Error(),
			Code:       "upstream_unavailable",
			Timestamp:  time.Now(),
			Path:       ctx.Request.URL.Path,
			Method:     ctx.Request.Method,
		}
	} else if sdkboxlite.IsInvalidState(err) || sdkboxlite.IsStopped(err) || errdefs.IsConflict(err) {
		return common_errors.ErrorResponse{
			StatusCode: http.StatusConflict,
			Message:    fmt.Sprintf("conflict: %s", err.Error()),
			Code:       CodeInvalidState,
			Timestamp:  time.Now(),
			Path:       ctx.Request.URL.Path,
			Method:     ctx.Request.Method,
		}
	} else if sdkboxlite.IsInvalidArgument(err) || errdefs.IsInvalidArgument(err) {
		return common_errors.ErrorResponse{
			StatusCode: http.StatusBadRequest,
			Message:    fmt.Sprintf("bad request: %s", err.Error()),
			Code:       CodeInvalidArgument,
			Timestamp:  time.Now(),
			Path:       ctx.Request.URL.Path,
			Method:     ctx.Request.Method,
		}
	} else if errdefs.IsNotImplemented(err) {
		return common_errors.ErrorResponse{
			StatusCode: http.StatusNotImplemented,
			Message:    err.Error(),
			Code:       "NOT_IMPLEMENTED",
			Timestamp:  time.Now(),
			Path:       ctx.Request.URL.Path,
			Method:     ctx.Request.Method,
		}
	} else if sdkboxlite.IsNotFound(err) || errdefs.IsNotFound(err) {
		return common_errors.ErrorResponse{
			StatusCode: http.StatusNotFound,
			Message:    fmt.Sprintf("not found: %s", err.Error()),
			Code:       "not_found",
			Timestamp:  time.Now(),
			Path:       ctx.Request.URL.Path,
			Method:     ctx.Request.Method,
		}
	} else if errdefs.IsUnauthorized(err) || strings.Contains(err.Error(), "unauthorized") {
		return common_errors.ErrorResponse{
			StatusCode: http.StatusUnauthorized,
			Message:    fmt.Sprintf("unauthorized: %s", err.Error()),
			Code:       "UNAUTHORIZED",
			Timestamp:  time.Now(),
			Path:       ctx.Request.URL.Path,
			Method:     ctx.Request.Method,
		}
	} else if errdefs.IsInternal(err) {
		if strings.Contains(err.Error(), "unable to find user") {
			return common_errors.ErrorResponse{
				StatusCode: http.StatusBadRequest,
				Message:    util.ExtractErrorPart(err.Error()),
				Code:       "BAD_REQUEST",
				Timestamp:  time.Now(),
				Path:       ctx.Request.URL.Path,
				Method:     ctx.Request.Method,
			}
		}
	}

	return common_errors.ErrorResponse{
		StatusCode: http.StatusInternalServerError,
		Message:    err.Error(),
		Code:       "INTERNAL_SERVER_ERROR",
		Timestamp:  time.Now(),
		Path:       ctx.Request.URL.Path,
		Method:     ctx.Request.Method,
	}
}
