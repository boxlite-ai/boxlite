// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package controllers

import (
	"context"
	"errors"
	"net/http"
	"strings"

	"github.com/gin-gonic/gin"
)

var (
	errUploadOffset     = errors.New("upload offset does not match the committed offset")
	errUploadAppendBusy = errors.New("an upload append is already in progress")
	errUploadFinishing  = errors.New("upload completion is in progress")
	errUploadState      = errors.New("upload is not receiving chunks")
	errUploadTotal      = errors.New("upload total does not match the committed offset")
	errUploadTimeout    = errors.New("upload session timed out")
	errUploadCancelled  = errors.New("upload cancelled")
	errUploadBoxStopped = errors.New("upload box stopped or was replaced")
)

const maxRetainedErrorBytes = 2048

type uploadFailure struct {
	class   sdkErrorClass
	message string
}

func (e uploadFailure) Error() string { return e.message }

func retainUploadError(err error) error {
	if err == nil {
		return nil
	}
	class, message := uploadErrorDetails(err)
	message = strings.ToValidUTF8(message[:min(len(message), maxRetainedErrorBytes)], "")
	if message == "" {
		message = class.code
	}
	return uploadFailure{class: class, message: strings.Clone(message)}
}

func uploadErrorDetails(err error) (sdkErrorClass, string) {
	var retained uploadFailure
	if errors.As(err, &retained) {
		return retained.class, retained.message
	}
	switch {
	case errors.Is(err, errUploadBoxStopped):
		return sdkErrorClass{http.StatusConflict, "StoppedError", "box_stopped"}, err.Error()
	case errors.Is(err, errUploadOffset):
		return sdkErrorClass{http.StatusConflict, "ConflictError", "upload_offset_mismatch"}, err.Error()
	case errors.Is(err, errUploadAppendBusy):
		return sdkErrorClass{http.StatusConflict, "ConflictError", "upload_append_in_progress"}, err.Error()
	case errors.Is(err, errUploadFinishing):
		return sdkErrorClass{http.StatusConflict, "ConflictError", "completion_in_progress"}, err.Error()
	case errors.Is(err, errUploadTotal):
		return sdkErrorClass{http.StatusConflict, "ConflictError", "upload_total_mismatch"}, err.Error()
	case errors.Is(err, errUploadState), errors.Is(err, errUploadCancelled):
		return sdkErrorClass{http.StatusConflict, "ConflictError", "upload_state_conflict"}, err.Error()
	case errors.Is(err, errUploadTimeout), errors.Is(err, context.DeadlineExceeded):
		return sdkErrorClass{http.StatusGatewayTimeout, "TimeoutError", "upload_timeout"}, err.Error()
	default:
		return copyErrorDetails(err)
	}
}

func respondUploadError(ctx *gin.Context, err error) {
	if errors.Is(err, errUploadFinishing) {
		ctx.Header("Retry-After", "1")
	}
	class, message := uploadErrorDetails(err)
	respondError(ctx, class.status, message, class.errorType, class.code)
}
