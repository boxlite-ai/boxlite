// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package proxy

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"net/url"
	"strings"
	"testing"
)

func checkLoginError(t *testing.T, response *httptest.ResponseRecorder, status int, code string) {
	t.Helper()
	checkPreviewError(t, previewResponse{Code: response.Code, Header: response.Header(), Body: response.Body.String()}, status, code)
	for _, cookie := range response.Result().Cookies() {
		if cookie.Name == tunnelSessionCookie {
			t.Fatal("login failure issued a tunnel session")
		}
	}
}

func loginTestCallback(t *testing.T, p *Proxy, token http.HandlerFunc) (string, *http.Cookie) {
	t.Helper()
	var server *httptest.Server
	server = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		if r.URL.Path == "/token" {
			if token != nil {
				token(w, r)
				return
			}
			_, _ = w.Write([]byte(`{"access_token":"owner-key","token_type":"Bearer"}`))
			return
		}
		_ = json.NewEncoder(w).Encode(map[string]string{
			"issuer": server.URL, "authorization_endpoint": server.URL + "/authorize", "token_endpoint": server.URL + "/token", "jwks_uri": server.URL + "/keys",
		})
	}))
	t.Cleanup(server.Close)
	p.config.Oidc.Domain = server.URL
	p.config.Oidc.ClientId = "proxy"

	ctx, _ := loginContext(privateTestURL)
	location, err := p.getAuthUrl(ctx, wakeTestBoxID)
	if err != nil {
		t.Fatal(err)
	}
	ctx, start := loginContext(location)
	p.StartTunnelLogin(ctx)
	if start.Code != 302 {
		t.Fatalf("login setup = %d %s", start.Code, start.Body)
	}
	state := ctx.Query("state")
	return "https://proxy.test/callback?code=login-code&state=" + url.QueryEscape(state), start.Result().Cookies()[0]
}

func TestOIDCExchange(t *testing.T) {
	for _, tc := range []struct {
		name     string
		upstream int
		body     string
		want     int
		code     string
	}{
		{"invalid grant", 400, `{"error":"invalid_grant"}`, 401, "unauthenticated"},
		{"provider failure", 500, `{"error":"server_error"}`, 502, "upstream_unavailable"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			p, _ := privateAuthProxy(t)
			address, pkce := loginTestCallback(t, p, func(w http.ResponseWriter, _ *http.Request) {
				w.WriteHeader(tc.upstream)
				_, _ = w.Write([]byte(tc.body))
			})
			ctx, w := loginContext(address, pkce)
			p.AuthCallback(ctx)
			checkLoginError(t, w, tc.want, tc.code)
		})
	}
}

func TestTunnelSessionLookup(t *testing.T) {
	for _, tc := range []struct {
		upstream, want int
		code           string
	}{
		{401, 401, "unauthenticated"}, {403, 403, "permission_denied"}, {404, 404, "not_found"},
		{500, 502, "upstream_unavailable"}, {200, 502, "upstream_unavailable"},
	} {
		t.Run(http.StatusText(tc.upstream), func(t *testing.T) {
			p, _ := privateAuthProxy(t)
			address, pkce := loginTestCallback(t, p, nil)
			apiFixture(t, p, func(w http.ResponseWriter, r *http.Request) {
				if !strings.HasSuffix(r.URL.Path, "/session") {
					t.Errorf("unexpected API request %s", r.URL.Path)
				}
				apiFailure(w, tc.upstream, tc.code, "session lookup rejected")
			})
			ctx, w := loginContext(address, pkce)
			p.AuthCallback(ctx)
			checkLoginError(t, w, tc.want, tc.code)
		})
	}
}

func TestOversizedLoginHandoff(t *testing.T) {
	p, grant := privateAuthProxy(t)
	address, pkce := loginTestCallback(t, p, nil)
	apiFixture(t, p, func(w http.ResponseWriter, r *http.Request) {
		if !strings.HasSuffix(r.URL.Path, "/session") {
			t.Errorf("unexpected API request %s", r.URL.Path)
		}
		_ = json.NewEncoder(w).Encode(map[string]any{"grant": grant, "userId": strings.Repeat("u", 4000)})
	})
	ctx, w := loginContext(address, pkce)
	p.AuthCallback(ctx)
	checkLoginError(t, w, 500, "internal")
}

func TestHandoffConsumptionFailure(t *testing.T) {
	for _, tc := range []struct {
		name      string
		apiStatus int
		apiCode   string
		want      int
		code      string
	}{
		{"unreadable grant", 200, "", 502, "upstream_unavailable"},
		{"expired", 403, "unauthenticated", 401, "unauthenticated"},
		{"Invalid or expired login handoff", 403, "permission_denied", 401, "unauthenticated"},
		{"service credential", 401, "unauthenticated", 502, "upstream_unavailable"},
		{"service permission", 403, "permission_denied", 502, "upstream_unavailable"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			p, _ := privateAuthProxy(t)
			apiFixture(t, p, func(w http.ResponseWriter, r *http.Request) {
				if tc.apiStatus == http.StatusOK {
					_, _ = w.Write([]byte(`{"grant":"not-a-signed-grant"}`))
				} else {
					apiFailure(w, tc.apiStatus, tc.apiCode, tc.name)
				}
			})
			address := strings.TrimSuffix(privateTestURL, "/") + loginCallbackPath + "?" + loginTicketQuery + "=ticket"
			ctx, w := loginContext(address)
			p.FinishTunnelLogin(ctx)
			checkLoginError(t, w, tc.want, tc.code)
		})
	}
}

func TestFinalAccessRecheck(t *testing.T) {
	p, grant := privateAuthProxy(t)
	nonce := &http.Cookie{Name: loginCookie, Value: "browser"}
	state := loginState{Grant: *grant, ReturnTo: privateTestURL, NonceHash: loginDigest(nonce.Value)}
	signed, err := p.sessionCodec().Encode("boxlite-login-handoff", loginHandoff{State: state, UserID: "owner"})
	if err != nil {
		t.Fatal(err)
	}
	for _, tc := range []struct {
		upstream, want int
		code           string
	}{
		{404, 404, "not_found"},
		{503, 502, "upstream_unavailable"},
	} {
		t.Run(http.StatusText(tc.upstream), func(t *testing.T) {
			apiFixture(t, p, func(w http.ResponseWriter, r *http.Request) {
				if strings.HasSuffix(r.URL.Path, "/tunnel-handoff") {
					_ = json.NewEncoder(w).Encode(map[string]string{"grant": signed})
					return
				}
				apiFailure(w, tc.upstream, tc.code, "final access lookup failed")
			})
			address := strings.TrimSuffix(privateTestURL, "/") + loginCallbackPath + "?" + loginTicketQuery + "=ticket"
			ctx, w := loginContext(address, nonce)
			p.FinishTunnelLogin(ctx)
			checkLoginError(t, w, tc.want, tc.code)
		})
	}
}

// The session lookup answers a valid grant other than the one the login
// started with: the tunnel changed under the login, which is a refusal. A
// missing user or malformed grant is a bad gateway.
func TestLoginSessionGrantChanged(t *testing.T) {
	for _, tc := range []struct {
		name   string
		change func(*tunnelGrant)
		user   string
		want   int
		code   string
	}{
		{"changed grant", func(grant *tunnelGrant) { grant.Generation++ }, "owner", http.StatusForbidden, "permission_denied"},
		{"changed grant id", func(grant *tunnelGrant) { grant.ID = "other-grant" }, "owner", http.StatusForbidden, "permission_denied"},
		{"no user", func(*tunnelGrant) {}, "", http.StatusBadGateway, "upstream_unavailable"},
		{"missing grant id", func(grant *tunnelGrant) { grant.ID = "" }, "owner", http.StatusBadGateway, "upstream_unavailable"},
		{"invalid generation", func(grant *tunnelGrant) { grant.Generation = 0 }, "owner", http.StatusBadGateway, "upstream_unavailable"},
		{"mismatched box", func(grant *tunnelGrant) { grant.BoxID = "OtherBox1234" }, "owner", http.StatusBadGateway, "upstream_unavailable"},
		{"mismatched port", func(grant *tunnelGrant) { grant.Port = 8080 }, "owner", http.StatusBadGateway, "upstream_unavailable"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			p, grant := privateAuthProxy(t)
			address, pkce := loginTestCallback(t, p, nil)
			answered := *grant
			tc.change(&answered)
			apiFixture(t, p, func(w http.ResponseWriter, _ *http.Request) {
				_ = json.NewEncoder(w).Encode(map[string]any{"grant": answered, "userId": tc.user})
			})
			ctx, w := loginContext(address, pkce)
			p.AuthCallback(ctx)
			checkLoginError(t, w, tc.want, tc.code)
		})
	}
}
