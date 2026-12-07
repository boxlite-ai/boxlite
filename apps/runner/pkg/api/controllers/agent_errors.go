// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package controllers

import (
	"context"
	"errors"
	"net/http"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	commonerrors "github.com/boxlite-ai/common-go/pkg/errors"
	"github.com/boxlite-ai/runner/pkg/api/middlewares"
	"github.com/gin-gonic/gin"
)

type agentErrorDetail struct {
	Message   string  `json:"message"`
	Type      string  `json:"type"`
	Code      string  `json:"code"`
	RequestID *string `json:"request_id,omitempty"`
}

type agentErrorResponse struct {
	Error agentErrorDetail `json:"error"`
}

// agentError maps SDK error codes to the same HTTP contract as the Rust core.
func agentError(err error, requestID string) (int, agentErrorResponse) {
	class := internalSDKError
	message := "internal error"
	var sdkError *boxlite.Error
	var bodyLimit *http.MaxBytesError
	switch {
	case errors.Is(err, boxlite.ErrRuntimeClosed), errors.Is(err, context.Canceled), errors.Is(err, context.DeadlineExceeded):
		// Runtime close carries ErrInvalidState in the SDK. A live HTTP caller
		// can retry when the runner is available, so it receives 503.
		class = sdkErrorClass{http.StatusServiceUnavailable, "UpstreamUnavailableError", "upstream_unavailable"}
		message = err.Error()
	case errors.As(err, &sdkError):
		class = classifySDKError(sdkError.Code)
		message = sdkError.Message
	case errors.As(err, &bodyLimit):
		class = classifySDKError(boxlite.ErrResourceExhausted)
		class.status = http.StatusRequestEntityTooLarge
		message = err.Error()
	}
	detail := agentErrorDetail{Message: message, Type: class.errorType, Code: class.code}
	if requestID != "" {
		detail.RequestID = &requestID
	}
	return class.status, agentErrorResponse{Error: detail}
}

func writeAgentError(ctx *gin.Context, err error) {
	if ctx.Request.Context().Err() != nil {
		return
	}
	status, body := agentError(err, ctx.GetHeader("X-Request-Id"))
	ctx.JSON(status, body)
}

// AgentAuthentication keeps the shared token check and translates its failure
// to the agent API's error envelope before the outer error middleware runs.
func AgentAuthentication(token string) gin.HandlerFunc {
	authenticate := middlewares.AuthMiddleware(token)
	return func(ctx *gin.Context) {
		authenticate(ctx)
		if !ctx.IsAborted() || ctx.Writer.Written() {
			return
		}
		for _, item := range ctx.Errors {
			var unauthorized *commonerrors.UnauthorizedError
			if errors.As(item.Err, &unauthorized) {
				ctx.Errors = nil
				closeUnreadAgentBody(ctx)
				detail := agentErrorDetail{Message: "unauthorized", Type: "AuthError", Code: "unauthenticated"}
				if requestID := ctx.GetHeader("X-Request-Id"); requestID != "" {
					detail.RequestID = &requestID
				}
				ctx.JSON(http.StatusUnauthorized, agentErrorResponse{Error: detail})
				return
			}
		}
	}
}
