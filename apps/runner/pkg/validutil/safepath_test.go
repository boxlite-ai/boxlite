// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package validutil

import (
	"strings"
	"testing"
)

func TestSafePathElement(t *testing.T) {
	t.Run("returns accepted identifiers unchanged", func(t *testing.T) {
		for _, id := range []string{
			"0a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d",
			"cozy-otter-AbC123",
			"vol_2024",
			"archive.boxlite",
			strings.Repeat("a", MaxPathElementLen),
		} {
			got, err := SafePathElement(id)
			if err != nil {
				t.Fatalf("SafePathElement(%q) = %v, want accepted", id, err)
			}
			if got != id {
				t.Fatalf("SafePathElement(%q) = %q, want an identical copy", id, got)
			}
		}
	})

	t.Run("rejects anything that could reshape a path", func(t *testing.T) {
		for _, id := range []string{
			"",
			".",
			"..",
			"../etc",
			"a/b",
			`a\b`,
			"/abs",
			`C:abs`,
			".hidden",
			"-leading-dash",
			"_leading-underscore",
			"sp ace",
			"semi;colon",
			"nul\x00byte",
			"unicode-\u00e9",
			strings.Repeat("a", MaxPathElementLen+1),
		} {
			if got, err := SafePathElement(id); err == nil {
				t.Fatalf("SafePathElement(%q) = %q, want rejected", id, got)
			}
		}
	})

}
