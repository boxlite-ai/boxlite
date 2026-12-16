// Copyright 2025 BoxLite AI (originally Daytona Platforms Inc.
// Modified by BoxLite AI, 2025-2026
// SPDX-License-Identifier: AGPL-3.0

package middlewares

import (
	"errors"
	"strings"

	"github.com/boxlite-ai/runner/internal/constants"
	"github.com/gin-gonic/gin"

	common_errors "github.com/boxlite-ai/common-go/pkg/errors"
)

func AuthMiddleware(apiToken string) gin.HandlerFunc {
	return func(ctx *gin.Context) {
		authHeader := ctx.GetHeader(constants.BOXLITE_AUTHORIZATION_HEADER)
		if authHeader == "" {
			authHeader = ctx.GetHeader(constants.AUTHORIZATION_HEADER)
		}

		ctx.Request.Header.Del(constants.BOXLITE_AUTHORIZATION_HEADER)

		// A refused Runner credential is the platform's own fault, not the caller's. The Runner
		// answers the refusal it saw (401) and names the cause; the API turns it into the
		// customer-facing answer, and records it as an internal failure when a job hit it.
		if authHeader == "" {
			ctx.Header("X-BoxLite-Error-Code", "upstream_unavailable")
			ctx.Error(common_errors.NewUnauthorizedError(errors.New("authorization header required")))
			ctx.Abort()
			return
		}

		// Split "Bearer <token>"
		parts := strings.Split(authHeader, " ")
		if len(parts) != 2 || parts[0] != constants.BEARER_AUTH_HEADER {
			ctx.Header("X-BoxLite-Error-Code", "upstream_unavailable")
			ctx.Error(common_errors.NewUnauthorizedError(errors.New("invalid authorization header format")))
			ctx.Abort()
			return
		}

		token := parts[1]

		if token != apiToken {
			ctx.Header("X-BoxLite-Error-Code", "upstream_unavailable")
			ctx.Error(common_errors.NewUnauthorizedError(errors.New("invalid token")))
			ctx.Abort()
			return
		}

		// Authentication successful, continue to the next handler
		ctx.Next()
	}
}
