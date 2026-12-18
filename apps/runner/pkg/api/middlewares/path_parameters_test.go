// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package middlewares

import (
	"net/http/httptest"
	"testing"

	"github.com/gin-gonic/gin"
)

func TestAgentIdentifiersDecodeOnce(t *testing.T) {
	r := gin.New()
	h := WithAgentPathRouting(r)
	r.GET("/v1/boxes/:box/agents/:agent", func(c *gin.Context) {
		c.String(200, "%s/%s", c.Param("box"), c.Param("agent"))
	})
	w := httptest.NewRecorder()
	h.ServeHTTP(w, httptest.NewRequest("GET", "/v1/boxes/one+two/agents/a%2Fb%252Fc", nil))
	if w.Code != 200 || w.Body.String() != "one+two/a/b%2Fc" {
		t.Fatalf("decoded identifier: %d %s", w.Code, w.Body)
	}
	const broken = "/v1/boxes/demo/agents/%zz"
	if path := agentRoutingPath(broken); path != "" {
		t.Errorf("malformed path canonicalized to %q", path)
	}
	// Exercise the middleware directly, before net/http can discard a bad RawPath.
	req := httptest.NewRequest("GET", "/v1/boxes/demo/agents/a", nil)
	req.URL.RawPath = broken
	w = httptest.NewRecorder()
	r.ServeHTTP(w, req)
	if w.Code != 400 {
		t.Errorf("malformed identifier: %d %s", w.Code, w.Body)
	}
}
