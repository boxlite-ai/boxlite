// Copyright 2025 BoxLite AI (originally Daytona Platforms Inc.
// Modified by BoxLite AI, 2025-2026
// SPDX-License-Identifier: AGPL-3.0

package common

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"strings"
	"syscall"

	sdkboxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/containerd/errdefs"

	"github.com/boxlite-ai/runner/pkg/models"
)

// Patterns that indicate recoverable errors mapped to their recovery types
var recoverableErrorPatterns = map[models.RecoveryType][]string{
	models.RecoveryTypeStorageExpansion: {
		"no space left on device",
		"storage limit",
		"disk quota exceeded",
	},
	// Add more recovery types here as needed:
	// dto.RecoveryTypeNetworkFailure: {
	//     "network unreachable",
	//     "connection timeout",
	// },
}

// DeduceRecoveryType determines if an error reason indicates a recoverable error
// and returns the appropriate recovery type, or UnknownRecoveryType if not recoverable
func DeduceRecoveryType(errorReason string) models.RecoveryType {
	if errorReason == "" {
		return models.UnknownRecoveryType
	}

	errorReasonLower := strings.ToLower(errorReason)

	for recoveryType, patterns := range recoverableErrorPatterns {
		for _, pattern := range patterns {
			if strings.Contains(errorReasonLower, pattern) {
				return recoveryType
			}
		}
	}

	return models.UnknownRecoveryType
}

// IsRecoverable checks if an error reason is recoverable (any type)
func IsRecoverable(errorReason string) bool {
	return DeduceRecoveryType(errorReason) != models.UnknownRecoveryType
}

// The codes a failed box job is recorded under by the control plane. The next
// request for the box is answered by them.
const (
	CodeInvalidArgument   = "invalid_argument"
	CodeInvalidState      = "invalid_state"
	CodeResourceExhausted = "resource_exhausted"
	CodeEngineUnavailable = "engine_unavailable"
)

// ErrBoxMissing says the runner no longer holds a box the control plane
// assigned to it. It is a missing resource to whoever asks for it, and the
// platform's failure to whoever asks why.
var ErrBoxMissing = fmt.Errorf("box missing from runner: %w", errdefs.ErrNotFound)

// FailureCode is what a failed box job says about who can fix it. The
// runtime's typed errors name the caller's part, and so does a full disk the
// runtime reported: that is the box's own quota. A write the runner itself
// made running out of space is the runner's disk instead. A box the runner
// lost, a job out of time and a runtime that closed are the platform's.
// Anything else names nothing.
func FailureCode(err error) string {
	if err == nil {
		return ""
	}
	var runtimeErr *sdkboxlite.Error
	switch {
	case sdkboxlite.IsInvalidArgument(err), errdefs.IsInvalidArgument(err):
		return CodeInvalidArgument
	case sdkboxlite.IsInvalidState(err) && !errors.Is(err, sdkboxlite.ErrRuntimeClosed), errdefs.IsConflict(err):
		return CodeInvalidState
	case errors.Is(err, ErrBoxMissing),
		errors.Is(err, context.DeadlineExceeded),
		errors.Is(err, sdkboxlite.ErrRuntimeClosed),
		errors.Is(err, syscall.ENOSPC):
		return CodeEngineUnavailable
	}
	if errors.As(err, &runtimeErr) {
		switch runtimeErr.Code {
		case sdkboxlite.ErrEngine:
			return CodeEngineUnavailable
		case sdkboxlite.ErrResourceExhausted:
			return CodeResourceExhausted
		}
	}
	if IsRecoverable(err.Error()) {
		return CodeResourceExhausted
	}
	return ""
}

// FormatRecoverableError adds a classification without turning an ordinary
// failure into a recovery report. The API uses the presence of recoverable
// to decide whether a late CREATE_BOX completion can reconcile the Box.
func FormatRecoverableError(err error) error {
	code := FailureCode(err)
	if code == "" {
		return err
	}
	report := struct {
		Reason      string `json:"errorReason"`
		Code        string `json:"code"`
		Recoverable bool   `json:"recoverable,omitempty"`
	}{err.Error(), code, IsRecoverable(err.Error())}
	b, marshalErr := json.Marshal(report)
	if marshalErr != nil {
		return err
	}
	return errors.New(string(b))
}
