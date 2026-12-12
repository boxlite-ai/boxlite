// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package proxy

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"net/url"
	"strings"
	"testing"

	"github.com/coreos/go-oidc/v3/oidc"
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

func writeLoginTestGrant(w http.ResponseWriter, grant *tunnelGrant) {
	_ = json.NewEncoder(w).Encode(tunnelAccessGrant{*grant, boxBillingOwner{OrganizationID: "org"}})
}

func TestErrorCodeR046BrowserLoginPreparation(t *testing.T) {
	for _, name := range []string{"access API outage", "state too large"} {
		t.Run(name, func(t *testing.T) {
			p, grant := privateAuthProxy(t)
			p.config.Oidc.ClientId = "proxy"
			calls := 0
			apiFixture(t, p, func(w http.ResponseWriter, r *http.Request) {
				calls++
				if calls == 2 && name == "access API outage" {
					apiFailure(w, 503, "upstream_unavailable", "API unavailable")
					return
				}
				writeLoginTestGrant(w, grant)
			})
			path, status, code := "", 502, "upstream_unavailable"
			if name == "state too large" {
				path, status, code = strings.Repeat("a", 4000), 500, "internal"
			}
			r := httptest.NewRequest(http.MethodGet, privateTestURL+path, nil)
			r.Header.Set("Accept", "text/html")
			checkPreviewError(t, proxyErrorRequest(p, r), status, code)
		})
	}
}

func loginTestProvider(t *testing.T, p *Proxy, token http.HandlerFunc) {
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
}

func loginTestCallback(t *testing.T, p *Proxy, grant *tunnelGrant) (string, *http.Cookie, *http.Cookie) {
	t.Helper()
	ctx, initial := loginContext(privateTestURL)
	location, err := p.getAuthUrl(ctx, grant.BoxID)
	if err != nil {
		t.Fatal(err)
	}
	ctx, start := loginContext(location)
	p.StartTunnelLogin(ctx)
	if start.Code != 302 {
		t.Fatalf("login setup = %d %s", start.Code, start.Body)
	}
	state := ctx.Query("state")
	return "https://proxy.test/callback?code=login-code&state=" + url.QueryEscape(state), start.Result().Cookies()[0], initial.Result().Cookies()[0]
}

func TestErrorCodeR047OIDCExchange(t *testing.T) {
	for _, tc := range []struct {
		name     string
		upstream int
		body     string
		want     int
		code     string
	}{
		{"invalid grant", 400, `{"error":"invalid_grant"}`, 401, "unauthenticated"},
		{"provider failure", 500, `{"error":"server_error"}`, 502, "upstream_unavailable"},
		{"timeout", 0, "", 504, "timeout"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			p, grant := privateAuthProxy(t)
			loginTestProvider(t, p, func(w http.ResponseWriter, r *http.Request) {
				w.WriteHeader(tc.upstream)
				_, _ = w.Write([]byte(tc.body))
			})
			address, pkce, _ := loginTestCallback(t, p, grant)
			ctx, w := loginContext(address, pkce)
			if tc.upstream == 0 {
				client := &http.Client{Transport: previewRoundTripper(func(r *http.Request) (*http.Response, error) {
					if r.URL.Path == "/token" {
						return nil, context.DeadlineExceeded
					}
					return http.DefaultTransport.RoundTrip(r)
				})}
				ctx.Request = ctx.Request.WithContext(oidc.ClientContext(ctx.Request.Context(), client))
			}
			p.AuthCallback(ctx)
			checkLoginError(t, w, tc.want, tc.code)
		})
	}
}

func TestErrorCodeR048TunnelSessionLookup(t *testing.T) {
	for _, tc := range []struct {
		upstream, want int
		code           string
	}{
		{401, 401, "unauthenticated"}, {403, 403, "permission_denied"}, {404, 404, "not_found"},
		{500, 502, "upstream_unavailable"}, {200, 502, "upstream_unavailable"},
	} {
		t.Run(http.StatusText(tc.upstream), func(t *testing.T) {
			p, grant := privateAuthProxy(t)
			loginTestProvider(t, p, nil)
			address, pkce, _ := loginTestCallback(t, p, grant)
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

func TestErrorCodeR049HandoffIssuanceFailure(t *testing.T) {
	p, grant := privateAuthProxy(t)
	loginTestProvider(t, p, nil)
	address, pkce, _ := loginTestCallback(t, p, grant)
	apiFixture(t, p, func(w http.ResponseWriter, r *http.Request) {
		if strings.HasSuffix(r.URL.Path, "/session") {
			_ = json.NewEncoder(w).Encode(map[string]any{"grant": grant, "userId": "owner"})
			return
		}
		apiFailure(w, 401, "unauthenticated", "proxy credential rejected")
	})
	ctx, w := loginContext(address, pkce)
	p.AuthCallback(ctx)
	checkLoginError(t, w, 502, "upstream_unavailable")
}

func TestErrorCodeR050HandoffConsumptionFailure(t *testing.T) {
	for _, tc := range []struct {
		name      string
		apiStatus int
		apiCode   string
		want      int
		code      string
	}{
		{"missing", 0, "", 401, "unauthenticated"},
		{"expired", 403, "unauthenticated", 401, "unauthenticated"},
		{"service credential", 401, "unauthenticated", 502, "upstream_unavailable"},
		{"service permission", 403, "permission_denied", 502, "upstream_unavailable"},
		{"dependency", 503, "upstream_unavailable", 502, "upstream_unavailable"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			p, _ := privateAuthProxy(t)
			apiFixture(t, p, func(w http.ResponseWriter, r *http.Request) {
				if tc.apiStatus == 0 {
					t.Error("missing ticket reached upstream")
					return
				}
				apiFailure(w, tc.apiStatus, tc.apiCode, tc.name)
			})
			address := strings.TrimSuffix(privateTestURL, "/") + loginCallbackPath
			if tc.apiStatus != 0 {
				address += "?" + loginTicketQuery + "=ticket"
			}
			ctx, w := loginContext(address)
			p.FinishTunnelLogin(ctx)
			checkLoginError(t, w, tc.want, tc.code)
		})
	}
}

func TestErrorCodeR051UnreadableHandoffGrant(t *testing.T) {
	p, _ := privateAuthProxy(t)
	apiFixture(t, p, func(w http.ResponseWriter, _ *http.Request) {
		_, _ = w.Write([]byte(`{"grant":"not-a-signed-grant"}`))
	})
	ctx, w := loginContext(strings.TrimSuffix(privateTestURL, "/") + loginCallbackPath + "?" + loginTicketQuery + "=ticket")
	p.FinishTunnelLogin(ctx)
	checkLoginError(t, w, 502, "upstream_unavailable")
}

func checkLoginFinalAccess(t *testing.T, upstream, status int, code string) {
	t.Helper()
	p, grant := privateAuthProxy(t)
	loginTestProvider(t, p, nil)
	address, pkce, nonce := loginTestCallback(t, p, grant)
	var savedGrant string
	apiFixture(t, p, func(w http.ResponseWriter, r *http.Request) {
		switch {
		case strings.HasSuffix(r.URL.Path, "/session"):
			_ = json.NewEncoder(w).Encode(map[string]any{"grant": grant, "userId": "owner"})
		case strings.HasSuffix(r.URL.Path, "/tunnel-handoff"):
			var options map[string]string
			_ = json.NewDecoder(r.Body).Decode(&options)
			if options["grant"] != "" {
				savedGrant = options["grant"]
				_, _ = w.Write([]byte(`{"ticket":"ticket"}`))
			} else {
				_ = json.NewEncoder(w).Encode(map[string]string{"grant": savedGrant})
			}
		default:
			apiFailure(w, upstream, code, "final access lookup failed")
		}
	})
	ctx, exchanged := loginContext(address, pkce)
	p.AuthCallback(ctx)
	if exchanged.Code != 302 {
		t.Fatalf("callback setup = %d %s", exchanged.Code, exchanged.Body)
	}
	ctx, w := loginContext(exchanged.Header().Get("Location"), nonce)
	p.FinishTunnelLogin(ctx)
	checkLoginError(t, w, status, code)
}

func TestErrorCodeR052FinalAccessUnavailable(t *testing.T) {
	checkLoginFinalAccess(t, 503, 502, "upstream_unavailable")
}

func TestErrorCodeR053FinalAccessHidden(t *testing.T) {
	checkLoginFinalAccess(t, 404, 404, "not_found")
}

func TestErrorCodeR054LoginInputAndDiscovery(t *testing.T) {
	p, grant := privateAuthProxy(t)
	ctx, response := loginContext("https://proxy.test/login?state=invalid")
	p.StartTunnelLogin(ctx)
	t.Run("invalid state", func(t *testing.T) { checkLoginError(t, response, 400, "invalid_argument") })
	loginTestProvider(t, p, nil)
	address, pkce, _ := loginTestCallback(t, p, grant)
	t.Run("callback parameters", func(t *testing.T) {
		ctx, response := loginContext(strings.Replace(address, "code=login-code", "code=", 1), pkce)
		p.AuthCallback(ctx)
		checkLoginError(t, response, 400, "invalid_argument")
	})
	t.Run("missing browser state", func(t *testing.T) {
		ctx, response := loginContext(address)
		p.AuthCallback(ctx)
		checkLoginError(t, response, 401, "unauthenticated")
	})
	t.Run("handoff encoding failure", func(t *testing.T) {
		apiFixture(t, p, func(w http.ResponseWriter, r *http.Request) {
			if !strings.HasSuffix(r.URL.Path, "/session") {
				t.Errorf("unexpected API request %s", r.URL.Path)
			}
			_ = json.NewEncoder(w).Encode(map[string]any{"grant": grant, "userId": strings.Repeat("u", 4000)})
		})
		ctx, response := loginContext(address, pkce)
		p.AuthCallback(ctx)
		checkLoginError(t, response, 500, "internal")
	})
	t.Run("discovery failure", func(t *testing.T) {
		p.config.Oidc.Domain += "/missing"
		ctx, response := loginContext(address, pkce)
		p.AuthCallback(ctx)
		checkLoginError(t, response, 502, "upstream_unavailable")
	})
}
