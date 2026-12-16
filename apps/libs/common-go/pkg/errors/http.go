// Copyright 2025 BoxLite AI (originally Daytona Platforms Inc.
// Modified by BoxLite AI, 2025-2026
// SPDX-License-Identifier: Apache-2.0

package errors

import (
	"encoding/json"
	"fmt"
	"net/http"
	"time"
)

// ErrorResponse represents the error response structure
//
//	@Description	Error response
//	@Schema			ErrorResponse
type ErrorResponse struct {
	StatusCode int       `json:"statusCode" example:"400" binding:"required"`
	Message    string    `json:"message" example:"Bad request" binding:"required"`
	Code       string    `json:"code,omitempty" example:"BAD_REQUEST"`
	BoxID      string    `json:"boxId,omitempty"`
	JobStatus  string    `json:"jobStatus,omitempty"`
	Timestamp  time.Time `json:"timestamp" example:"2023-01-01T12:00:00Z" binding:"required"`
	Path       string    `json:"path" example:"/api/resource" binding:"required"`
	Method     string    `json:"method,omitempty" example:"GET"`
	// Recoverable and Progress come with an explained Box failure.
	Recoverable *bool           `json:"recoverable,omitempty" example:"false"`
	Progress    json.RawMessage `json:"progress,omitempty"`
} //	@name	ErrorResponse

type CustomError struct {
	StatusCode int
	Message    string
	Code       string
	BoxID      string
	JobStatus  string
	RetryAfter string
	// Recoverable and Progress come with an explained Box failure.
	Recoverable *bool
	Progress    json.RawMessage
}

func (e *CustomError) IsRetryable() bool {
	switch e.StatusCode {
	case http.StatusBadGateway, http.StatusGatewayTimeout:
		return true
	}

	return false
}

func (e *CustomError) Error() string {
	return e.Message
}

func NewCustomError(statusCode int, message, code string) error {
	return &CustomError{
		StatusCode: statusCode,
		Message:    message,
		Code:       code,
	}
}

// WriteError writes a flat error response to an HTTP writer before it is committed.
func WriteError(w http.ResponseWriter, failure *CustomError) {
	if failure.RetryAfter != "" {
		w.Header().Set("Retry-After", failure.RetryAfter)
	}
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(failure.StatusCode)
	_ = json.NewEncoder(w).Encode(struct {
		Message   string `json:"message"`
		Code      string `json:"code"`
		BoxID     string `json:"boxId,omitempty"`
		JobStatus string `json:"jobStatus,omitempty"`

		Recoverable *bool           `json:"recoverable,omitempty"`
		Progress    json.RawMessage `json:"progress,omitempty"`
	}{
		Message: failure.Message, Code: failure.Code, BoxID: failure.BoxID, JobStatus: failure.JobStatus,
		Recoverable: failure.Recoverable, Progress: failure.Progress,
	})
}

type NotFoundError struct {
	Message string
}

func NewNotFoundError(err error) error {
	return &NotFoundError{
		Message: fmt.Sprintf("not found: %s", err.Error()),
	}
}

func (e *NotFoundError) Error() string {
	return e.Message
}

type InvalidBodyRequestError struct {
	Message string
}

func (e *InvalidBodyRequestError) Error() string {
	return e.Message
}

func NewInvalidBodyRequestError(err error) error {
	return &InvalidBodyRequestError{
		Message: fmt.Sprintf("invalid body request: %s", err.Error()),
	}
}

type UnauthorizedError struct {
	Message string
}

func (e *UnauthorizedError) Error() string {
	return e.Message
}

func NewUnauthorizedError(err error) error {
	return &UnauthorizedError{
		Message: fmt.Sprintf("unauthorized: %s", err.Error()),
	}
}

type ConflictError struct {
	Message string
}

func (e *ConflictError) Error() string {
	return e.Message
}

type BadRequestError struct {
	Message string
}

func (e *BadRequestError) Error() string {
	return e.Message
}

func NewBadRequestError(err error) error {
	return &BadRequestError{
		Message: fmt.Sprintf("bad request: %s", err.Error()),
	}
}

type ForbiddenError struct {
	Message string
}

func (e *ForbiddenError) Error() string {
	return e.Message
}

type RequestTimeoutError struct {
	Message string
}

func (e *RequestTimeoutError) Error() string {
	return e.Message
}

type GoneError struct {
	Message string
}

func (e *GoneError) Error() string {
	return e.Message
}

type InternalServerError struct {
	Message string
}

func (e *InternalServerError) Error() string {
	return e.Message
}

func NewInternalServerError(err error) error {
	return &InternalServerError{
		Message: fmt.Sprintf("internal server error: %s", err.Error()),
	}
}

type UnprocessableEntityError struct {
	Message string
}

func (e *UnprocessableEntityError) Error() string {
	return e.Message
}
