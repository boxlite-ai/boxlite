// Copyright 2025 BoxLite AI (originally Daytona Platforms Inc.
// Modified by BoxLite AI, 2025-2026
// SPDX-License-Identifier: AGPL-3.0

package middlewares

import (
	"errors"
	"net/http"

	common_errors "github.com/boxlite-ai/common-go/pkg/errors"
	"github.com/boxlite-ai/runner/pkg/common"
	"github.com/gin-gonic/gin"
)

func RecoverableErrorsMiddleware() gin.HandlerFunc {
	return func(ctx *gin.Context) {
		ctx.Next()
		if ctx.Writer.Written() || len(ctx.Errors) == 0 {
			return
		}
		err := ctx.Errors.Last()
		// Only a background job treats a missing assigned Box as a platform failure.
		if errors.Is(err.Err, common.ErrBoxMissing) {
			return
		}
		var status int
		var code string
		switch common.FailureCode(err.Err) {
		case common.CodeResourceExhausted:
			status, code = http.StatusTooManyRequests, common.CodeResourceExhausted
		case common.CodeEngineUnavailable:
			status, code = http.StatusServiceUnavailable, "upstream_unavailable"
			ctx.Header("Retry-After", "5")
		default:
			return
		}
		err.Err = common_errors.NewCustomError(status, common.FormatRecoverableError(err.Err).Error(), code)
		err.Type = gin.ErrorTypePublic
	}
}
