// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package middlewares

import (
	"net/http"
	"net/url"
	"strings"

	"github.com/gin-gonic/gin"
)

// WithAgentPathRouting preserves escaped slashes within Agent identifiers.
// Legacy routes match the decoded URL path.
func WithAgentPathRouting(router *gin.Engine) http.Handler {
	router.UseRawPath = true
	router.UnescapePathValues = false
	router.Use(func(ctx *gin.Context) {
		if ctx.Request.URL.RawPath == "" {
			return // Gin used URL.Path, which net/http already decoded.
		}
		for i := range ctx.Params {
			// Gin's built-in unescaping treats a literal '+' as a space.
			value, err := url.PathUnescape(ctx.Params[i].Value)
			if err != nil {
				ctx.AbortWithStatus(http.StatusBadRequest)
				return
			}
			ctx.Params[i].Value = value
		}
	})
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.RawPath != "" {
			rawPath := agentRoutingPath(r.URL.EscapedPath())
			if rawPath == "" && isAgentNamespace(strings.SplitN(r.URL.Path, "/", 6)) {
				// An escaped separator must not move a legacy request into
				// the Agent namespace when Gin falls back to URL.Path.
				http.NotFound(w, r)
				return
			}
			if rawPath != r.URL.RawPath {
				request := *r
				target := *r.URL
				target.RawPath = rawPath
				request.URL = &target
				r = &request
			}
		}
		router.ServeHTTP(w, r)
	})
}

func agentRoutingPath(path string) string {
	segments := strings.Split(path, "/")
	if len(segments) < 5 {
		return ""
	}
	for i, escaped := range segments {
		segment, err := url.PathUnescape(escaped)
		if err != nil {
			return ""
		}
		// Canonicalize individual segments so encoded route names match
		// without introducing separators inside an identifier.
		segments[i] = url.PathEscape(segment)
	}
	if !isAgentNamespace(segments) {
		return ""
	}
	return strings.Join(segments, "/")
}

func isAgentNamespace(segments []string) bool {
	return len(segments) >= 5 && segments[0] == "" && segments[1] == "v1" &&
		segments[2] == "boxes" && segments[4] == "agents"
}
