// Copyright 2025 BoxLite AI (originally Daytona Platforms Inc.
// Modified by BoxLite AI, 2025-2026
// SPDX-License-Identifier: AGPL-3.0

package middlewares

import (
	"encoding/json"
	"errors"
	"net/http"
	"strings"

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
		// Only the lifecycle group reports typed job failures. All other
		// routes retain the original storage recovery response.
		if route := ctx.FullPath(); route != "/boxes" && !strings.HasPrefix(route, "/boxes/") {
			if common.IsRecoverable(err.Err.Error()) {
				body, marshalErr := json.Marshal(map[string]any{
					"errorReason": err.Err.Error() + " - you may attempt a recovery action",
					"recoverable": true,
				})
				if marshalErr == nil {
					ctx.Errors = []*gin.Error{{
						Err:  common_errors.NewCustomError(http.StatusBadRequest, string(body), "BAD_REQUEST"),
						Type: gin.ErrorTypePublic,
					}}
				}
			}
			return
		}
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
