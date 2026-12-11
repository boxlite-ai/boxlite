// Copyright 2025 BoxLite AI (originally Daytona Platforms Inc.
// Modified by BoxLite AI, 2025-2026
// SPDX-License-Identifier: AGPL-3.0

package middlewares

import (
	"net/http"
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

		scheme, token, ok := strings.Cut(authHeader, " ")
		var message string
		switch {
		case apiToken == "":
			message = "runner token is not configured"
		case authHeader == "":
			message = "authorization header required"
		case !ok || scheme != constants.BEARER_AUTH_HEADER || strings.ContainsRune(token, ' '):
			message = "invalid authorization header format"
		case token != apiToken:
			message = "invalid runner token"
		}
		if message != "" {
			// A refused Runner credential is the platform's own fault, not the caller's. The Runner
			// answers the refusal it saw (401) and names the cause; the API turns it into the
			// customer-facing answer, and records it as an internal failure when a job hit it.
			ctx.Header("X-BoxLite-Error-Code", "upstream_unavailable")
			_ = ctx.Error(common_errors.NewCustomError(http.StatusUnauthorized, message, "unauthenticated"))
			ctx.Abort()
			return
		}

		ctx.Next()
	}
}
