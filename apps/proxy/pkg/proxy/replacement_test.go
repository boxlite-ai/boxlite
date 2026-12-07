// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package proxy

import (
	"context"
	"crypto/hmac"
	"crypto/sha256"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strconv"
	"strings"
	"testing"
	"time"

	apiclient "github.com/boxlite-ai/boxlite/libs/api-client-go"
	commonerrors "github.com/boxlite-ai/common-go/pkg/errors"
	"github.com/gin-gonic/gin"
)

func TestPrivateSupervisorReplacementCanFinishAfterBalanceTurnsNegative(t *testing.T) {
	const host = "3000-d-416243644566313233343536.proxy.test"
	const path = "/.boxlite/sv/deploy"
	p, _ := privateAuthProxy(t)
	p.billing.replace("negative", map[string]bool{"org-1": true})
	expires := strconv.FormatInt(time.Now().Unix()+30, 10)
	sign := func(method, path string) string {
		mac := hmac.New(sha256.New, []byte(p.config.ProxyApiKey))
		mac.Write([]byte(strings.Join([]string{"boxlite-replacement-v1", expires, method, host, path}, "\n")))
		return fmt.Sprintf("%s.%x", expires, mac.Sum(nil))
	}
	for _, tc := range []struct {
		name, path, proof string
		authorized        bool
		want              int
	}{
		{"replacement", path, sign("POST", path), true, 200},
		{"ordinary", path, "", true, 403},
		{"wrong route", "/.boxlite/sv/restart", sign("POST", path), true, 403},
		{"wrong method", path, sign("GET", path), true, 403},
		{"forged service proof", path, "forged", true, 403},
		{"missing tunnel credential", path, sign("POST", path), false, 401},
	} {
		t.Run(tc.name, func(t *testing.T) {
			r := httptest.NewRequest("POST", "https://"+host+tc.path, nil)
			if tc.authorized {
				r.Header.Set(accessTokenHeader, privateTestToken)
			}
			r.Header.Set(replacementProofHeader, tc.proof)
			w := httptest.NewRecorder()
			var verified bool
			router := gin.New()
			router.Use(commonerrors.NewErrorMiddleware(func(_ *gin.Context, err error) commonerrors.ErrorResponse {
				return commonerrors.ErrorResponse{StatusCode: 500, Message: err.Error()}
			}))
			router.POST("/*path", func(c *gin.Context) {
				target, err := p.GetProxyTarget(c)
				defer stopActivityPoll(c)
				if r.Header.Get(replacementProofHeader) != "" {
					t.Fatal("proof reached downstream")
				}
				if err == nil {
					verified, _ = c.Request.Context().Value(activeReplacementKey{}).(bool)
					if target == nil || !verified {
						t.Fatal("replacement lost its authorized wake")
					}
				}
			})
			sanitizeTunnelRequests(router).ServeHTTP(w, r)
			if w.Code != tc.want || verified != (tc.want == 200) {
				t.Fatalf("status=%d verified=%t", w.Code, verified)
			}
		})
	}
}

func TestEnsureReadyPreservesBillingRefusalAndTrustedReplacement(t *testing.T) {
	api := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get(activeReplacementHeader) == "1" {
			w.WriteHeader(204)
			return
		}
		w.WriteHeader(403)
		fmt.Fprint(w, `{"code":"insufficient_balance","message":"Insufficient balance. Top up your organization to continue."}`)
	}))
	defer api.Close()
	config := apiclient.NewConfiguration()
	config.Servers[0].URL = api.URL
	p := &Proxy{apiclient: apiclient.NewAPIClient(config)}
	if err := p.wakeBox(context.Background(), "box", time.Now().Add(time.Second)); err != errInsufficientBalance {
		t.Fatalf("ordinary wake = %v", err)
	}
	if err := p.wakeBox(context.WithValue(context.Background(), activeReplacementKey{}, true), "box", time.Now().Add(time.Second)); err != nil {
		t.Fatalf("committed replacement wake: %v", err)
	}
}
