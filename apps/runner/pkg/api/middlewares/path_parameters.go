// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package middlewares

import (
	"net/http"
	"net/url"

	"github.com/gin-gonic/gin"
)

// UseEscapedPathParameters lets escaped slashes stay within one route segment.
func UseEscapedPathParameters(router *gin.Engine) {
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
}
