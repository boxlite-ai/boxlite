/*
 * Copyright 2025 BoxLite AI (originally Daytona Platforms Inc.
 * SPDX-License-Identifier: AGPL-3.0
 */

package executor

type StartBoxPayload struct {
	AuthToken          *string           `json:"authToken,omitempty"`
	Metadata           map[string]string `json:"metadata,omitempty"`
	RuntimeLogsEnabled bool              `json:"runtimeLogsEnabled,omitempty"`
}
