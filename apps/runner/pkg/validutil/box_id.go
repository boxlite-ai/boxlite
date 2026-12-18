// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package validutil

import "github.com/google/uuid"

// BoxID accepts the public Cloud ID and the canonical UUID used by older Boxes.
func BoxID(id string) bool {
	if len(id) == 12 {
		for _, ch := range id {
			if !(ch >= 'a' && ch <= 'z' || ch >= 'A' && ch <= 'Z' || ch >= '0' && ch <= '9') {
				return false
			}
		}
		return true
	}
	parsed, err := uuid.Parse(id)
	return err == nil && parsed != uuid.Nil && parsed.String() == id
}
