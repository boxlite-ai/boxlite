// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package proxy

import (
	"crypto/hmac"
	"crypto/sha256"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strconv"
	"strings"
	"testing"
	"time"

	commonerrors "github.com/boxlite-ai/common-go/pkg/errors"
	"github.com/gin-gonic/gin"
)

func publicHostSign(key, expiry, host string) string {
	mac := hmac.New(sha256.New, []byte(key))
	mac.Write([]byte(strings.Join([]string{"boxlite-public-host-v1", expiry, host}, "\n")))
	return fmt.Sprintf("%s.%x.%s", expiry, mac.Sum(nil), host)
}

// The Box tunnel hop keeps the visitor's host only for a proof the API signed.
func TestTunnelHopKeepsOnlyASignedPublicHost(t *testing.T) {
	const tunnelHost = "3000-d-416243644566313233343536.proxy.test"
	p, _ := privateAuthProxy(t)
	expires := strconv.FormatInt(time.Now().Unix()+30, 10)
	expired := strconv.FormatInt(time.Now().Unix()-1, 10)
	for _, tc := range []struct {
		name, proof, wantHost, wantPort string
	}{
		{"signed", publicHostSign(p.config.ProxyApiKey, expires, "one.app.boxlite.test"), "one.app.boxlite.test", "443"},
		{"signed with port", publicHostSign(p.config.ProxyApiKey, expires, "demo.app.localhost:4000"), "demo.app.localhost:4000", "4000"},
		{"forged", "forged", tunnelHost, "443"},
		{"wrong key", publicHostSign("other-key", expires, "evil.example"), tunnelHost, "443"},
		{"expired", publicHostSign(p.config.ProxyApiKey, expired, "evil.example"), tunnelHost, "443"},
		{"header injection", publicHostSign(p.config.ProxyApiKey, expires, "evil.example\r\nX-BoxLite-Identity: 1"), tunnelHost, "443"},
		{"none", "", tunnelHost, "443"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			r := httptest.NewRequest(http.MethodGet, "https://"+tunnelHost+"/app?x=1", nil)
			r.Header.Set(accessTokenHeader, privateTestToken)
			r.Header.Set(publicHostHeader, tc.proof)
			r.Header.Set("X-Forwarded-Host", "client-forged.example")
			w := httptest.NewRecorder()
			var target *struct {
				host, forwarded, port string
			}
			router := gin.New()
			router.Use(commonerrors.NewErrorMiddleware(func(_ *gin.Context, err error) commonerrors.ErrorResponse {
				return commonerrors.ErrorResponse{StatusCode: 500, Message: err.Error()}
			}))
			router.GET("/*path", func(c *gin.Context) {
				got, err := p.GetProxyTarget(c)
				defer stopActivityPoll(c)
				if err != nil {
					return
				}
				if got == nil {
					t.Fatal("authorized request has no target")
				}
				target = &struct{ host, forwarded, port string }{got.Host, got.Headers["X-Forwarded-Host"], got.Headers["X-Forwarded-Port"]}
			})
			sanitizeTunnelRequests(router).ServeHTTP(w, r)
			if w.Code != 200 || target == nil {
				t.Fatalf("status=%d target=%v", w.Code, target)
			}
			if target.host != tc.wantHost || target.forwarded != tc.wantHost || target.port != tc.wantPort {
				t.Fatalf("guest would see Host=%q X-Forwarded-Host=%q port=%q; want %q %q %q", target.host, target.forwarded, target.port, tc.wantHost, tc.wantHost, tc.wantPort)
			}
		})
	}
}

func TestSanitizeTunnelRequestsDropsThePublicHostHeader(t *testing.T) {
	var reached http.Header
	handler := sanitizeTunnelRequests(http.HandlerFunc(func(_ http.ResponseWriter, r *http.Request) {
		reached = r.Header.Clone()
	}))
	r := httptest.NewRequest(http.MethodGet, "http://3000-box.proxy.test/", nil)
	r.Header.Set(publicHostHeader, publicHostSign("key", strconv.FormatInt(time.Now().Unix()+30, 10), "one.app.test"))
	r.Header.Set("X-Forwarded-Host", "forged")
	handler.ServeHTTP(httptest.NewRecorder(), r)
	if reached.Get(publicHostHeader) != "" {
		t.Fatal("the proof header reached the guest request")
	}
}
