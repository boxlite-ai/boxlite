// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package proxy

import (
	"bytes"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	apiclient "github.com/boxlite-ai/boxlite/libs/api-client-go"
	"github.com/boxlite-ai/proxy/cmd/proxy/config"
)

const privateTestURL = "https://3000-d-416243644566313233343536.proxy.test/"
const privateTestToken = "blt_test-external-token"

func TestPrivateTunnelStripsTokenOnSupervisorRequests(t *testing.T) {
	const boxID = "AbCdEf123456"
	const controlHeader = "X-BoxLite-Control"
	const controlSecret = "supervisor-test-secret"
	for _, test := range []struct{ method, path string }{
		{http.MethodGet, ".boxlite/sv/health"},
		{http.MethodGet, ".boxlite/sv/files"},
		{http.MethodPut, ".boxlite/sv/files"},
		{http.MethodDelete, ".boxlite/sv/files"},
	} {
		t.Run(test.method+"/"+test.path, func(t *testing.T) {
			configuration := apiclient.NewConfiguration()
			configuration.Servers[0].URL = "https://api.test"
			grant, err := json.Marshal(tunnelAccessGrant{tunnelGrant{ID: "private", BoxID: boxID, Port: 3000, Generation: 1}, boxBillingOwner{OrganizationID: "org-1"}})
			if err != nil {
				t.Fatal(err)
			}
			configuration.HTTPClient = &http.Client{Transport: previewRoundTripper(func(r *http.Request) (*http.Response, error) {
				if r.Method != http.MethodPost || r.URL.Path != "/preview/"+boxID+"/tunnels/3000/access" {
					t.Fatalf("unexpected Preview request: %s %s", r.Method, r.URL.Path)
				}
				var proof struct {
					Token string `json:"token"`
				}
				if err := json.NewDecoder(r.Body).Decode(&proof); err != nil || proof.Token != privateTestToken {
					t.Fatalf("Preview did not receive the tunnel token: %v", err)
				}
				if r.Header.Get(controlHeader) != "" {
					t.Fatal("the Supervisor control secret reached Preview")
				}
				return &http.Response{StatusCode: http.StatusOK, Body: io.NopCloser(bytes.NewReader(grant))}, nil
			})}
			p := &Proxy{
				apiclient: apiclient.NewAPIClient(configuration),
				config:    &config.Config{ProxyApiKey: "proxy-test-signing-key-with-32-bytes"},
			}
			request := httptest.NewRequest(test.method, privateTestURL+test.path, nil)
			request.Header.Set(accessTokenHeader, privateTestToken)
			request.Header.Set(controlHeader, controlSecret)
			if err := p.authorizeTunnel(httptest.NewRecorder(), request, boxID, 3000); err != nil {
				t.Fatal(err)
			}
			if request.Header.Get(accessTokenHeader) != "" {
				t.Fatal("the tunnel token reached the guest request")
			}
			if request.Header.Get(controlHeader) != controlSecret {
				t.Fatal("the control secret was lost before reaching the Supervisor")
			}
		})
	}
}

func privateAuthProxy(t *testing.T) (*Proxy, *tunnelGrant) {
	t.Helper()
	return privateAuthProxyWithMembers(t, nil)
}

// privateAuthProxyWithMembers fakes an API that admits a browser user only
// while members lists them; nil members admits every user.
func privateAuthProxyWithMembers(t *testing.T, members map[string]bool) (*Proxy, *tunnelGrant) {
	t.Helper()
	grant := &tunnelGrant{ID: "tunnel-private", BoxID: "AbCdEf123456", Port: 3000, Generation: 1}
	api := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if strings.HasSuffix(r.URL.Path, "/access") && r.Method == http.MethodGet {
			if r.Header.Get("X-Forwarded-For") == "" {
				t.Error("visitor IP missing from platform credential check")
			}
			if r.Header.Get("Authorization") == "Bearer invalid" {
				apiFailure(w, 401, "unauthenticated", "invalid credential")
				return
			}
			if r.Header.Get("Authorization") != "Bearer owner-key" {
				apiFailure(w, 404, "not_found", "box not found")
				return
			}
			_, _ = w.Write([]byte("true"))
			return
		}
		if r.Method != http.MethodPost || !strings.HasSuffix(r.URL.Path, "/tunnels/3000/access") {
			w.WriteHeader(404)
			return
		}
		var body struct {
			Token  *string `json:"token"`
			UserID string  `json:"userId"`
		}
		if json.NewDecoder(r.Body).Decode(&body) != nil {
			w.WriteHeader(400)
			return
		}
		if grant.Generation == 0 {
			w.WriteHeader(404)
			return
		}
		if body.UserID != "" && members != nil && !members[body.UserID] {
			apiFailure(w, 404, "not_found", "box not found")
			return
		}
		if body.Token != nil && !grant.IsPublic && *body.Token != privateTestToken {
			apiFailure(w, 403, "", "Invalid tunnel token")
			return
		}
		_ = json.NewEncoder(w).Encode(tunnelAccessGrant{*grant, boxBillingOwner{OrganizationID: "org-1"}})
	}))
	t.Cleanup(api.Close)
	proxy := newTunnelProxy(t, http.StatusOK)
	cfg := apiclient.NewConfiguration()
	cfg.Servers[0].URL = api.URL
	proxy.apiclient = apiclient.NewAPIClient(cfg)
	proxy.config.ProxyApiKey = "proxy-test-signing-key-with-32-bytes"
	proxy.config.ProxyProtocol = "https"
	return proxy, grant
}

func tokenSession(t *testing.T, p *Proxy) *http.Cookie {
	t.Helper()
	r := httptest.NewRequest(http.MethodGet, privateTestURL+"?"+accessTokenQuery+"="+privateTestToken+"&app=a%20b", nil)
	r.Header.Set("Authorization", "Bearer guest-application-token")
	w := httptest.NewRecorder()
	if err := p.authorizeTunnel(w, r, "AbCdEf123456", 3000); err != nil {
		t.Fatal(err)
	}
	if r.URL.RawQuery != "app=a%20b" || strings.Contains(r.RequestURI, privateTestToken) {
		t.Fatal("token reached guest URL")
	}
	if r.Header.Get("Authorization") != "Bearer guest-application-token" {
		t.Fatal("application credential was consumed")
	}
	cookies := w.Result().Cookies()
	if len(cookies) != 1 {
		t.Fatalf("session cookies = %v", cookies)
	}
	cookie := cookies[0]
	if cookie.Name != tunnelSessionCookie || cookie.Domain != "" || cookie.Path != "/" || !cookie.Secure || !cookie.HttpOnly || cookie.MaxAge != 3600 || cookie.SameSite != http.SameSiteLaxMode {
		t.Fatalf("unsafe session attributes: %v", cookie)
	}
	return cookie
}

func TestPrivateTunnelSessionScopeRenewalAndRevocation(t *testing.T) {
	p, grant := privateAuthProxy(t)
	cookie := tokenSession(t, p)
	request := func() *http.Request {
		r := httptest.NewRequest(http.MethodGet, privateTestURL, nil)
		r.AddCookie(cookie)
		return r
	}
	w := httptest.NewRecorder()
	r := request()
	r.AddCookie(&http.Cookie{Name: "app_session", Value: "keep"})
	if err := p.authorizeTunnel(w, r, grant.BoxID, grant.Port); err != nil {
		t.Fatal(err)
	}
	if len(w.Result().Cookies()) != 0 {
		t.Fatal("fresh session was unnecessarily renewed")
	}
	if r.Header.Get("Cookie") != "app_session=keep" {
		t.Fatal("platform cookie reached guest")
	}
	var session tunnelSession
	if err := p.sessionCodec().Decode(tunnelSessionCookie, cookie.Value, &session); err != nil {
		t.Fatal(err)
	}
	session.IssuedAt = time.Now().Add(-50 * time.Minute).Unix()
	session.ExpiresAt = session.IssuedAt + 3600
	cookie.Value, _ = p.sessionCodec().Encode(tunnelSessionCookie, session)
	w = httptest.NewRecorder()
	if err := p.authorizeTunnel(w, request(), grant.BoxID, grant.Port); err != nil {
		t.Fatal(err)
	}
	if len(w.Result().Cookies()) != 1 {
		t.Fatal("near-expiry session was not renewed")
	}
	for _, mutate := range []func(){
		func() { grant.ID = "another-tunnel" },
		func() { grant.ID = session.Grant.ID; grant.Generation++ },
	} {
		mutate()
		if err := p.authorizeTunnel(httptest.NewRecorder(), request(), grant.BoxID, grant.Port); err == nil || err.StatusCode != 401 {
			t.Fatalf("old session accepted: %v", err)
		}
	}
	grant.Generation = 0
	if err := p.authorizeTunnel(httptest.NewRecorder(), request(), grant.BoxID, grant.Port); err == nil || err.StatusCode != 404 {
		t.Fatalf("revoked tunnel accepted: %v", err)
	}
}

func TestPrivateTunnelRejectsInvalidExplicitCredentialsAndForeignOrigins(t *testing.T) {
	p, grant := privateAuthProxy(t)
	cookie := tokenSession(t, p)
	for _, test := range []struct {
		name, header, value string
		status              int
	}{
		{"invalid token", accessTokenHeader, "invalid", 401},
		{"invalid API key", platformAuthorizationHeader, "Bearer invalid", 401},
		{"foreign origin", "Origin", "https://4000-other.proxy.test", 403},
		{"same-site sibling", "Sec-Fetch-Site", "same-site", 403},
		// Only a request with no Fetch Metadata at all may lack Sec-Fetch-Site.
		{"partial fetch metadata: mode", "Sec-Fetch-Mode", "cors", 403},
		{"partial fetch metadata: dest", "Sec-Fetch-Dest", "empty", 403},
		{"partial fetch metadata: user", "Sec-Fetch-User", "?1", 403},
	} {
		t.Run(test.name, func(t *testing.T) {
			r := httptest.NewRequest(http.MethodGet, privateTestURL, nil)
			r.AddCookie(cookie)
			r.Header.Set(test.header, test.value)
			if err := p.authorizeTunnel(httptest.NewRecorder(), r, grant.BoxID, grant.Port); err == nil || err.StatusCode != test.status {
				t.Fatalf("expected %d, got %v", test.status, err)
			}
		})
	}
	// The MAC remains valid, but the actual target differs from the signed box.
	grant.BoxID = "OtherBox1234"
	r := httptest.NewRequest(http.MethodGet, "https://3000-OtherBox1234.proxy.test/", nil)
	r.AddCookie(cookie)
	if err := p.authorizeTunnel(httptest.NewRecorder(), r, grant.BoxID, grant.Port); err == nil || err.StatusCode != 401 {
		t.Fatalf("cross-box session accepted: %v", err)
	}
}

func TestPrivateTunnelConnectUsesAPIKeyWithoutSettingCookie(t *testing.T) {
	p, grant := privateAuthProxy(t)
	r := httptest.NewRequest(http.MethodConnect, privateTestURL, nil)
	r.Header.Set(platformAuthorizationHeader, "Bearer owner-key")
	w := httptest.NewRecorder()
	if err := p.authorizeTunnel(w, r, grant.BoxID, grant.Port); err != nil {
		t.Fatal(err)
	}
	if len(w.Result().Cookies()) != 0 || r.Header.Get(platformAuthorizationHeader) != "" {
		t.Fatal("CONNECT leaked credentials or issued browser state")
	}
}

// A platform key that authorized the request through the Authorization
// fallback is consumed; only an application's own Authorization reaches the guest.
func TestPrivateTunnelConsumesPlatformAuthorizationFallback(t *testing.T) {
	p, grant := privateAuthProxy(t)
	r := httptest.NewRequest(http.MethodGet, privateTestURL, nil)
	r.Header.Set("Authorization", "Bearer owner-key")
	if err := p.authorizeTunnel(httptest.NewRecorder(), r, grant.BoxID, grant.Port); err != nil {
		t.Fatal(err)
	}
	if r.Header.Get("Authorization") != "" {
		t.Fatal("platform credential reached guest")
	}
}

func TestPrivateTunnelExpiredCookieCanRecoverFromRetainedURL(t *testing.T) {
	p, grant := privateAuthProxy(t)
	cookie := tokenSession(t, p)
	var session tunnelSession
	_ = p.sessionCodec().Decode(tunnelSessionCookie, cookie.Value, &session)
	session.IssuedAt = time.Now().Add(-2 * time.Hour).Unix()
	session.ExpiresAt = session.IssuedAt + 3600
	cookie.Value, _ = p.sessionCodec().Encode(tunnelSessionCookie, session)
	for _, withToken := range []bool{false, true} {
		address := privateTestURL
		if withToken {
			address += "?" + accessTokenQuery + "=" + privateTestToken
		}
		r := httptest.NewRequest(http.MethodGet, address, nil)
		r.AddCookie(cookie)
		err := p.authorizeTunnel(httptest.NewRecorder(), r, grant.BoxID, grant.Port)
		if (err == nil) != withToken {
			t.Fatalf("retained token recovery = %t: %v", withToken, err)
		}
	}
}

func TestPrivateTunnelCookieAllowsSafeLoginReturnButNotSiblingFetch(t *testing.T) {
	p, grant := privateAuthProxy(t)
	cookie := tokenSession(t, p)
	for _, mode := range []string{"navigate", "cors", "websocket"} {
		r := httptest.NewRequest(http.MethodGet, privateTestURL, nil)
		r.AddCookie(cookie)
		r.Header.Set("Sec-Fetch-Site", "cross-site")
		r.Header.Set("Sec-Fetch-Mode", mode)
		r.Header.Set("Sec-Fetch-Dest", "document")
		err := p.authorizeTunnel(httptest.NewRecorder(), r, grant.BoxID, grant.Port)
		if (err == nil) != (mode == "navigate") {
			t.Fatalf("cross-site %s: %v", mode, err)
		}
	}
}

func TestPrivateTunnelUserSessionRechecksMembershipOnEveryRequest(t *testing.T) {
	members := map[string]bool{"member-user": true}
	p, grant := privateAuthProxyWithMembers(t, members)
	login := httptest.NewRecorder()
	if err := p.issueTunnelSession(login, grant, time.Now(), "member-user"); err != nil {
		t.Fatal(err)
	}
	cookie := login.Result().Cookies()[0]
	request := func() *http.Request {
		r := httptest.NewRequest(http.MethodGet, privateTestURL, nil)
		r.AddCookie(cookie)
		return r
	}
	if err := p.authorizeTunnel(httptest.NewRecorder(), request(), grant.BoxID, grant.Port); err != nil {
		t.Fatalf("member session rejected: %v", err)
	}
	delete(members, "member-user")
	if err := p.authorizeTunnel(httptest.NewRecorder(), request(), grant.BoxID, grant.Port); err == nil || err.StatusCode != 404 {
		t.Fatalf("removed member kept access: %v", err)
	}
}

func TestPrivateTunnelTokenReplacesUserSession(t *testing.T) {
	p, grant := privateAuthProxy(t)
	login := httptest.NewRecorder()
	if err := p.issueTunnelSession(login, grant, time.Now(), "former-member"); err != nil {
		t.Fatal(err)
	}
	r := httptest.NewRequest(http.MethodGet, privateTestURL+"?"+accessTokenQuery+"="+privateTestToken, nil)
	r.AddCookie(login.Result().Cookies()[0])
	w := httptest.NewRecorder()
	if err := p.authorizeTunnel(w, r, grant.BoxID, grant.Port); err != nil {
		t.Fatal(err)
	}
	cookies := w.Result().Cookies()
	if len(cookies) != 1 {
		t.Fatal("explicit token did not replace the organization session")
	}
	var session tunnelSession
	if err := p.sessionCodec().Decode(tunnelSessionCookie, cookies[0].Value, &session); err != nil || session.AuthKind != "token" || session.UserID != "" {
		t.Fatalf("external visitor still depends on organization membership: %v", err)
	}
}

func TestPublicTunnelIgnoresAccessTokensAndPlatformCredentials(t *testing.T) {
	p, grant := privateAuthProxy(t)
	repeated := "?" + accessTokenQuery + "=a&" + accessTokenQuery + "=b"
	for _, test := range []struct {
		name, query, header, value string
	}{
		{"invalid token", "?" + accessTokenQuery + "=invalid", "", ""},
		{"repeated token", repeated, "", ""},
		{"invalid platform credential", "", platformAuthorizationHeader, "Bearer invalid"},
		{"token with platform credential", "?" + accessTokenQuery + "=" + privateTestToken, platformAuthorizationHeader, "Bearer owner-key"},
	} {
		t.Run(test.name, func(t *testing.T) {
			grant.IsPublic = true
			r := httptest.NewRequest(http.MethodGet, privateTestURL+test.query, nil)
			if test.header != "" {
				r.Header.Set(test.header, test.value)
			}
			w := httptest.NewRecorder()
			if err := p.authorizeTunnel(w, r, grant.BoxID, grant.Port); err != nil {
				t.Fatalf("public tunnel refused: %v", err)
			}
			if r.URL.RawQuery != "" || r.Header.Get(platformAuthorizationHeader) != "" {
				t.Fatal("platform credential reached guest")
			}
			if len(w.Result().Cookies()) != 0 {
				t.Fatal("public tunnel issued a session")
			}
		})
	}
	grant.IsPublic = false
	r := httptest.NewRequest(http.MethodGet, privateTestURL+repeated, nil)
	if err := p.authorizeTunnel(httptest.NewRecorder(), r, grant.BoxID, grant.Port); err == nil || err.StatusCode != 400 {
		t.Fatalf("private tunnel accepted a repeated token: %v", err)
	}
}

func TestPlatformCredentialRefusalUsesBooleanCache(t *testing.T) {
	for _, tc := range []struct {
		name   string
		status int
		code   string
	}{
		{"invalid", http.StatusUnauthorized, "unauthenticated"},
		{"hidden box", http.StatusNotFound, "not_found"},
		{"denied", http.StatusForbidden, "permission_denied"},
		{"invalid request", http.StatusBadRequest, "invalid_argument"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			checks := 0
			p := platformCheckProxy(t, func(w http.ResponseWriter, _ *http.Request) {
				checks++
				apiFailure(w, tc.status, tc.code, "refused")
			})
			for attempt := 1; attempt <= 2; attempt++ {
				wantStatus, wantCode := tc.status, tc.code
				if attempt == 2 {
					wantStatus, wantCode = http.StatusUnauthorized, "unauthenticated"
				}
				refusal := p.authorizeTunnelBearer(httptest.NewRequest(http.MethodGet, privateTestURL, nil), "AbCdEf123456", "Bearer revoked-key")
				if refusal == nil || refusal.StatusCode != wantStatus || refusal.Code != wantCode {
					t.Fatalf("attempt %d: refusal = %+v, want %d %s", attempt, refusal, wantStatus, wantCode)
				}
			}
			if checks != 1 {
				t.Fatalf("access check reached the API %d times, want 1: the refusal is cached", checks)
			}
		})
	}
}

func TestPlatformCredentialCheckRetryBudget(t *testing.T) {
	for _, tc := range []struct{ status, attempts int }{
		{400, 1}, {429, 1}, {500, 1}, {503, 1}, {502, 3}, {504, 3},
	} {
		t.Run(http.StatusText(tc.status), func(t *testing.T) {
			checks := 0
			p := platformCheckProxy(t, func(w http.ResponseWriter, _ *http.Request) {
				checks++
				apiFailure(w, tc.status, "upstream_unavailable", "access unavailable")
			})
			refusal := p.authorizeTunnelBearer(httptest.NewRequest(http.MethodGet, privateTestURL, nil), "AbCdEf123456", "Bearer owner-key")
			if refusal == nil || checks != tc.attempts {
				t.Fatalf("HTTP %d: refusal %v after %d attempts, want %d", tc.status, refusal, checks, tc.attempts)
			}
		})
	}
}

// platformCheckProxy fakes an API that declares the tunnel and answers the
// platform credential check with check.
func platformCheckProxy(t *testing.T, check http.HandlerFunc) *Proxy {
	t.Helper()
	api := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.Method == http.MethodGet && strings.HasSuffix(r.URL.Path, "/access"):
			check(w, r)
		case r.Method == http.MethodPost && strings.HasSuffix(r.URL.Path, "/tunnels/3000/access"):
			_ = json.NewEncoder(w).Encode(tunnelAccessGrant{tunnelGrant{ID: "private", BoxID: "AbCdEf123456", Port: 3000, Generation: 1}, boxBillingOwner{OrganizationID: "org-1"}})
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	t.Cleanup(api.Close)
	p := newTunnelProxy(t, http.StatusOK)
	cfg := apiclient.NewConfiguration()
	cfg.Servers[0].URL = api.URL
	p.apiclient = apiclient.NewAPIClient(cfg)
	return p
}

func TestRepeatedAccessTokenIsLeftToTunnelPolicy(t *testing.T) {
	reached := false
	handler := sanitizeTunnelRequests(http.HandlerFunc(func(_ http.ResponseWriter, r *http.Request) {
		reached = r.URL.RawQuery == "app=1"
	}))
	w := httptest.NewRecorder()
	handler.ServeHTTP(w, httptest.NewRequest(http.MethodGet, privateTestURL+"?"+accessTokenQuery+"=a&"+accessTokenQuery+"=b&app=1", nil))
	if !reached {
		t.Fatalf("request stopped before tunnel policy: %d", w.Code)
	}
}
