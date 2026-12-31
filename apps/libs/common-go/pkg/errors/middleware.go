// Copyright 2025 BoxLite AI (originally Daytona Platforms Inc.
// Modified by BoxLite AI, 2025-2026
// SPDX-License-Identifier: Apache-2.0

package errors

import (
	"errors"
	"fmt"
	"log/slog"
	"net/http"
	"regexp"
	"runtime"
	"time"

	"github.com/gin-gonic/gin"
)

func NewErrorMiddleware(defaultErrorHandler func(ctx *gin.Context, err error) ErrorResponse) gin.HandlerFunc {
	return func(ctx *gin.Context) {
		ctx.Next()

		if ctx.Writer.Written() || len(ctx.Errors) == 0 {
			return
		}

		err := ctx.Errors.Last()
		response := func(status int, code, message string) ErrorResponse {
			return ErrorResponse{
				StatusCode: status,
				Code:       code,
				Message:    message,
				Timestamp:  time.Now(),
				Path:       ctx.Request.URL.Path,
				Method:     ctx.Request.Method,
			}
		}
		var body ErrorResponse
		switch e := err.Err.(type) {
		case *CustomError:
			if e.RetryAfter != "" && ctx.Writer.Header().Get("Retry-After") == "" {
				ctx.Header("Retry-After", e.RetryAfter)
			}
			body = response(e.StatusCode, e.Code, e.Message)
			body.BoxID, body.JobStatus = e.BoxID, e.JobStatus
			body.Recoverable, body.Progress = e.Recoverable, e.Progress
		case *NotFoundError:
			body = response(http.StatusNotFound, "not_found", e.Error())
		case *UnauthorizedError:
			body = response(http.StatusUnauthorized, "unauthenticated", e.Error())
		case *InvalidBodyRequestError:
			body = response(http.StatusBadRequest, "invalid_argument", e.Error())
		case *ConflictError:
			body = response(http.StatusConflict, "invalid_state", e.Error())
		case *BadRequestError:
			body = response(http.StatusBadRequest, "invalid_argument", ExtractErrorPart(e.Error()))
		case *ForbiddenError:
			body = response(http.StatusForbidden, "permission_denied", e.Error())
		case *RequestTimeoutError:
			body = response(http.StatusRequestTimeout, "timeout", e.Error())
		case *GoneError:
			body = response(http.StatusGone, "session_reaped", e.Error())
		case *InternalServerError:
			body = response(http.StatusInternalServerError, "internal", e.Error())
		case *UnprocessableEntityError:
			body = response(http.StatusUnprocessableEntity, "invalid_argument", e.Error())
		default:
			body = defaultErrorHandler(ctx, err)
		}

		if body.StatusCode == http.StatusInternalServerError {
			slog.Error("Internal Server Error",
				"path", ctx.Request.URL.Path,
				"method", ctx.Request.Method,
				"code", body.Code,
				"box_id", body.BoxID,
				"error", body.Message,
			)
		} else {
			logFn := slog.Warn
			if body.StatusCode >= http.StatusInternalServerError {
				logFn = slog.Error
			}
			logFn("API ERROR",
				"method", ctx.Request.Method,
				"URI", ctx.Request.URL.Path,
				"status", body.StatusCode,
				"code", body.Code,
				"box_id", body.BoxID,
				"error", body.Message,
			)
		}

		ctx.Header("Content-Type", "application/json")
		ctx.JSON(body.StatusCode, body)
	}
}

func ExtractErrorPart(errorMsg string) string {
	r := regexp.MustCompile(`(unable to find user [^:]+)`)

	matches := r.FindStringSubmatch(errorMsg)

	if len(matches) < 2 {
		return errorMsg
	}

	return fmt.Sprintf("bad request: %s", matches[1])
}

const maxStackTraceSize = 64 * 1024 // 64 KB

func Recovery() gin.HandlerFunc {
	return func(ctx *gin.Context) {
		defer func() {
			if err := recover(); err != nil {
				if errType, ok := err.(error); ok && errors.Is(errType, http.ErrAbortHandler) {
					// net/http's contract for this sentinel is "sever the
					// connection, log nothing". Recovering it here would let
					// net/http finish the response normally, so a client
					// reading a half-written streaming body would see a clean
					// EOF and take the truncated payload for a complete one.
					panic(errType)
				}

				slog.Error("panic recovered", "panic", err)
				// print caller stack
				buf := make([]byte, maxStackTraceSize)
				stackSize := runtime.Stack(buf, false)
				slog.Error("stack trace", "stack", string(buf[:stackSize]))

				if ctx.Writer.Written() {
					return
				}

				ctx.AbortWithStatusJSON(http.StatusInternalServerError, gin.H{
					"message": "An unexpected error occurred.",
					"code":    "internal",
				})
			}
		}()
		ctx.Next()
	}
}
