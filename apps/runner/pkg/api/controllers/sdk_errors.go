// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package controllers

import (
	"net/http"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
)

// The Rust REST client uses these codes to recover the original runtime error.
// Keep the HTTP classes aligned with BoxliteError::http() in src/shared/src/errors.rs.
type sdkErrorClass struct {
	status    int
	errorType string
	code      string
}

var internalSDKError = sdkErrorClass{http.StatusInternalServerError, "InternalError", "internal"}

var sdkErrorClasses = map[boxlite.ErrorCode]sdkErrorClass{
	boxlite.ErrInternal:            internalSDKError,
	boxlite.ErrNotFound:            {http.StatusNotFound, "NotFoundError", "not_found"},
	boxlite.ErrAlreadyExists:       {http.StatusConflict, "AlreadyExistsError", "already_exists"},
	boxlite.ErrInvalidState:        {http.StatusConflict, "InvalidStateError", "invalid_state"},
	boxlite.ErrInvalidArgument:     {http.StatusBadRequest, "InvalidArgumentError", "invalid_argument"},
	boxlite.ErrConfig:              {http.StatusInternalServerError, "ConfigError", "config_error"},
	boxlite.ErrStorage:             {http.StatusInternalServerError, "StorageError", "storage_error"},
	boxlite.ErrImage:               {http.StatusUnprocessableEntity, "ImageError", "image_pull_failed"},
	boxlite.ErrNetwork:             {http.StatusServiceUnavailable, "NetworkError", "network_unavailable"},
	boxlite.ErrExecution:           {http.StatusUnprocessableEntity, "ExecutionError", "execution_failed"},
	boxlite.ErrStopped:             {http.StatusConflict, "StoppedError", "stopped"},
	boxlite.ErrEngine:              {http.StatusServiceUnavailable, "EngineError", "engine_unavailable"},
	boxlite.ErrUnsupported:         {http.StatusBadRequest, "UnsupportedError", "unsupported"},
	boxlite.ErrDatabase:            {http.StatusInternalServerError, "DatabaseError", "database_error"},
	boxlite.ErrPortal:              {http.StatusServiceUnavailable, "UpstreamUnavailableError", "upstream_unavailable"},
	boxlite.ErrRpc:                 {http.StatusServiceUnavailable, "UpstreamUnavailableError", "upstream_unavailable"},
	boxlite.ErrRpcTransport:        {http.StatusServiceUnavailable, "UpstreamUnavailableError", "upstream_unavailable"},
	boxlite.ErrMetadata:            {http.StatusInternalServerError, "MetadataError", "metadata_error"},
	boxlite.ErrUnsupportedEngine:   {http.StatusBadRequest, "UnsupportedError", "unsupported"},
	boxlite.ErrResourceExhausted:   {http.StatusTooManyRequests, "ResourceExhaustedError", "resource_exhausted"},
	boxlite.ErrSessionReaped:       {http.StatusGone, "SessionReapedError", "session_reaped"},
	boxlite.ErrInsufficientBalance: {http.StatusForbidden, "InsufficientBalanceError", "insufficient_balance"},
}

func classifySDKError(code boxlite.ErrorCode) sdkErrorClass {
	if class, ok := sdkErrorClasses[code]; ok {
		return class
	}
	return internalSDKError
}
