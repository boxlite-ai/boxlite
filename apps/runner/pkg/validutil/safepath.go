// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

// Package validutil centralizes the validation of identifiers that end up
// inside filesystem paths.
package validutil

import (
	"fmt"
	"strings"
)

// MaxPathElementLen bounds a single path element well below the usual
// 255-byte file-name limit so a joined path never silently truncates.
const MaxPathElementLen = 128

// SafePathElement accepts an identifier that is about to become one element of
// a filesystem path and returns a copy of it that is safe to join.
//
// It rejects anything that could change the shape of the path: a path
// separator, a drive or volume prefix, a leading dot (which covers "." and
// ".."), and every character outside a conservative allowlist of letters,
// digits, "_", "-" and an interior ".". The accepted value is rebuilt from its
// validated characters instead of being returned as-is; the on-disk name is
// unchanged.
//
// The rebuild exists for static analysis, not for the runtime check. CodeQL's
// go/path-injection query follows request data into path operations and does
// not treat a preceding boolean check as a barrier: an identifier that was
// validated but then used in its original form is still reported. A copy
// assembled from validated characters ends that data flow, so callers can
// prove at the point of use that only a validated identifier reached the path.
func SafePathElement(id string) (string, error) {
	if id == "" || len(id) > MaxPathElementLen {
		return "", fmt.Errorf("identifier must be between 1 and %d bytes", MaxPathElementLen)
	}
	var safe strings.Builder
	safe.Grow(len(id))
	for i, r := range id {
		if !isPathElementRune(r) || (i == 0 && !isAlphaNumeric(r)) {
			return "", fmt.Errorf("identifier %q is not allowed in a path element", id)
		}
		safe.WriteRune(r)
	}
	return safe.String(), nil
}

func isPathElementRune(r rune) bool {
	return isAlphaNumeric(r) || r == '-' || r == '_' || r == '.'
}

func isAlphaNumeric(r rune) bool {
	return r >= 'a' && r <= 'z' || r >= 'A' && r <= 'Z' || r >= '0' && r <= '9'
}

// SafeRelativePath accepts a slash-separated relative path that is about to be
// joined under a trusted root and returns a rebuilt copy of it. Every segment
// must satisfy SafePathElement, so the result is relative, has no "." or ".."
// component, no empty component, and no backslash or drive syntax. Like
// SafePathElement it exists so static analysis can see that only validated
// segments reached the path.
func SafeRelativePath(path string) (string, error) {
	if path == "" || strings.HasPrefix(path, "/") || strings.ContainsAny(path, `\:`) {
		return "", fmt.Errorf("path %q must be a relative slash-separated path", path)
	}
	segments := strings.Split(path, "/")
	safe := make([]string, 0, len(segments))
	for _, segment := range segments {
		element, err := SafePathElement(segment)
		if err != nil {
			return "", fmt.Errorf("path %q: %w", path, err)
		}
		safe = append(safe, element)
	}
	return strings.Join(safe, "/"), nil
}
