// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package proxy

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	common_cache "github.com/boxlite-ai/common-go/pkg/cache"
	common_errors "github.com/boxlite-ai/common-go/pkg/errors"
	"github.com/gin-gonic/gin"
)

type previewRecorder struct{ *httptest.ResponseRecorder }

func (previewRecorder) CloseNotify() <-chan bool { return nil }

func previewRequest(method string) *http.Request {
	if method == http.MethodConnect {
		return httptest.NewRequest(method, "3000-d-416243644566313233343536.proxy.test:443", nil)
	}
	return httptest.NewRequest(method, privateTestURL, nil)
}

func proxyErrorRequest(p *Proxy, request *http.Request) previewResponse {
	recorder := httptest.NewRecorder()
	if request.Method == http.MethodConnect {
		p.handleTunnelConnect(recorder, request)
	} else {
		router := gin.New()
		router.Use(common_errors.Recovery(), common_errors.NewErrorMiddleware(func(_ *gin.Context, err error) common_errors.ErrorResponse {
			return common_errors.ErrorResponse{StatusCode: 500, Message: err.Error()}
		}))
		router.Any("/*path", func(ctx *gin.Context) {
			defer stopActivityPoll(ctx)
			p.handleHTTP(ctx)
		})
		router.ServeHTTP(previewRecorder{recorder}, request)
	}
	return previewResponse{Code: recorder.Code, Header: recorder.Header(), Body: recorder.Body.String()}
}

func checkPreviewError(t *testing.T, response previewResponse, status int, code string) {
	t.Helper()
	assertErrorResponse(t, response, status, code)
	if !strings.HasPrefix(response.Header.Get("Content-Type"), "application/json") {
		t.Errorf("Content-Type = %q", response.Header.Get("Content-Type"))
	}
}

func apiFixture(t *testing.T, p *Proxy, handler http.HandlerFunc) {
	t.Helper()
	server := httptest.NewServer(handler)
	t.Cleanup(server.Close)
	p.apiclient.GetConfig().Servers[0].URL = server.URL
}

func apiFailure(w http.ResponseWriter, status int, code, message string) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	_ = json.NewEncoder(w).Encode(common_errors.ErrorResponse{StatusCode: status, Code: code, Message: message})
}

func checkInboundFailure(t *testing.T, method string, handler http.HandlerFunc, status int, code string) {
	t.Helper()
	p := newTunnelProxy(t, http.StatusOK)
	p.boxInboundCache = common_cache.NewMapCache[bool](context.Background())
	apiFixture(t, p, handler)
	checkPreviewError(t, proxyErrorRequest(p, previewRequest(method)), status, code)
}

func TestErrorCodeR024HTTPInboundOutage(t *testing.T) {
	checkInboundFailure(t, http.MethodGet, func(w http.ResponseWriter, _ *http.Request) {
		apiFailure(w, 503, "upstream_unavailable", "inbound dependency unavailable")
	}, 503, "upstream_unavailable")
}

func TestErrorCodeR025ProxyCredentialRejected(t *testing.T) {
	for _, status := range []int{401, 403} {
		t.Run(http.StatusText(status), func(t *testing.T) {
			for _, route := range []string{"inbound", "runner", "ensure-ready"} {
				t.Run(route, func(t *testing.T) {
					runner := newFakeRunner(t)
					p := newWakeTestProxy(t, runner, newFakeAPI(t, runner, status))
					p.guestPortTransport = p.newGuestPortTransport()
					if route == "inbound" {
						p.boxInboundCache = common_cache.NewMapCache[bool](context.Background())
					}
					if route == "runner" {
						p.boxRunnerCache = common_cache.NewMapCache[RunnerInfo](context.Background())
					}
					apiFixture(t, p, func(w http.ResponseWriter, r *http.Request) {
						if strings.HasSuffix(r.URL.Path, "/tunnels/3000/access") {
							_ = json.NewEncoder(w).Encode(tunnelAccessGrant{tunnelGrant{ID: "public", BoxID: wakeTestBoxID, Port: 3000, IsPublic: true, Generation: 1}, boxBillingOwner{OrganizationID: "org"}})
							return
						}
						if status == http.StatusForbidden {
							apiFailure(w, status, "permission_denied", "Proxy credentials required")
							return
						}
						apiFailure(w, status, "unauthenticated", "proxy credential rejected")
					})
					previous := guestWakeBudget
					guestWakeBudget = 100 * time.Millisecond
					t.Cleanup(func() { guestWakeBudget = previous })
					for _, method := range []string{http.MethodGet, http.MethodConnect} {
						t.Run(method, func(t *testing.T) {
							checkPreviewError(t, proxyErrorRequest(p, previewRequest(method)), 503, "upstream_unavailable")
						})
					}
				})
			}
		})
	}
}

func TestErrorCodeR026MissingBox(t *testing.T) {
	for _, method := range []string{http.MethodGet, http.MethodConnect} {
		t.Run(method, func(t *testing.T) {
			checkInboundFailure(t, method, func(w http.ResponseWriter, _ *http.Request) {
				apiFailure(w, 404, "not_found", "box not found")
			}, 404, "not_found")
		})
	}
}

func checkWakeFailure(t *testing.T, apiStatus int, apiCode string, status int, code string, retryAfter bool) {
	t.Helper()
	previous := guestWakeBudget
	guestWakeBudget = 100 * time.Millisecond
	t.Cleanup(func() { guestWakeBudget = previous })
	runner := newFakeRunner(t)
	p := newWakeTestProxy(t, runner, newFakeAPI(t, runner, apiStatus))
	apiFixture(t, p, func(w http.ResponseWriter, r *http.Request) {
		switch {
		case strings.HasSuffix(r.URL.Path, "/ensure-ready"):
			w.Header().Set("Content-Type", "application/json")
			w.WriteHeader(apiStatus)
			_ = json.NewEncoder(w).Encode(map[string]string{"message": "box readiness failed", "code": apiCode, "boxId": wakeTestBoxID})
		case strings.HasSuffix(r.URL.Path, "/tunnels/3000/access"):
			_ = json.NewEncoder(w).Encode(tunnelAccessGrant{tunnelGrant{ID: "public", BoxID: wakeTestBoxID, Port: 3000, IsPublic: true, Generation: 1}, boxBillingOwner{OrganizationID: "org"}})
		default:
			w.WriteHeader(http.StatusNoContent)
		}
	})
	for _, method := range []string{http.MethodGet, http.MethodConnect} {
		t.Run(method, func(t *testing.T) {
			response := proxyErrorRequest(p, previewRequest(method))
			checkPreviewError(t, response, status, code)
			if code == "engine_unavailable" || code == "internal" {
				var body struct {
					BoxID string `json:"boxId"`
				}
				if err := json.Unmarshal([]byte(response.Body), &body); err != nil || body.BoxID != wakeTestBoxID {
					t.Fatalf("classified response lost Box identity: %s", response.Body)
				}
			}
			if (response.Header.Get("Retry-After") != "") != retryAfter {
				t.Errorf("Retry-After = %q, want presence %t", response.Header.Get("Retry-After"), retryAfter)
			}
		})
	}
}

func TestErrorCodeR028ClassifiedWakeFailure(t *testing.T) {
	t.Run("engine", func(t *testing.T) { checkWakeFailure(t, 503, "engine_unavailable", 503, "engine_unavailable", false) })
	t.Run("classified legacy status", func(t *testing.T) { checkWakeFailure(t, 400, "engine_unavailable", 503, "engine_unavailable", false) })
	t.Run("internal", func(t *testing.T) { checkWakeFailure(t, 500, "internal", 500, "internal", false) })
}

func TestErrorCodeR029SuspendedOrganization(t *testing.T) {
	checkWakeFailure(t, 403, "permission_denied", 403, "permission_denied", false)
}

func TestErrorCodeR030ConnectInboundOutage(t *testing.T) {
	checkInboundFailure(t, http.MethodConnect, func(w http.ResponseWriter, _ *http.Request) {
		apiFailure(w, 503, "upstream_unavailable", "inbound dependency unavailable")
	}, 503, "upstream_unavailable")
}

func TestErrorCodeR031AutoResumeOff(t *testing.T) {
	for _, code := range []string{"stopped", "invalid_state"} {
		t.Run(code, func(t *testing.T) { checkWakeFailure(t, 409, code, 409, code, false) })
	}
}

func TestErrorCodeR032UnexpectedWakeFailure(t *testing.T) {
	checkWakeFailure(t, 500, "", 503, "upstream_unavailable", true)
}

func TestErrorCodeR033UnknownBoxState(t *testing.T) {
	checkWakeFailure(t, 503, "upstream_unavailable", 503, "upstream_unavailable", false)
}

func TestErrorCodeR037HiddenBox(t *testing.T) {
	p, _ := privateAuthProxy(t)
	for _, method := range []string{http.MethodGet, http.MethodConnect} {
		t.Run(method, func(t *testing.T) {
			r := previewRequest(method)
			r.Header.Set(platformAuthorizationHeader, "Bearer other-organization-key")
			checkPreviewError(t, proxyErrorRequest(p, r), 404, "not_found")
		})
	}
}

func TestErrorCodeR039AccessDependencies(t *testing.T) {
	for _, route := range []string{"domain", "tunnel", "bearer"} {
		t.Run(route, func(t *testing.T) {
			p := newTunnelProxy(t, http.StatusOK)
			apiFixture(t, p, func(w http.ResponseWriter, r *http.Request) {
				if route == "bearer" && r.Method == http.MethodPost {
					_ = json.NewEncoder(w).Encode(tunnelAccessGrant{tunnelGrant{ID: "private", BoxID: wakeTestBoxID, Port: 3000, Generation: 1}, boxBillingOwner{OrganizationID: "org"}})
					return
				}
				apiFailure(w, 503, "upstream_unavailable", "dependency unavailable")
			})
			for _, method := range []string{http.MethodGet, http.MethodConnect} {
				t.Run(method, func(t *testing.T) {
					r := previewRequest(method)
					if route == "domain" {
						r.Host = "app.customer.example"
					}
					if route == "bearer" {
						r.Header.Set(platformAuthorizationHeader, "Bearer visitor")
					}
					checkPreviewError(t, proxyErrorRequest(p, r), 502, "upstream_unavailable")
				})
			}
		})
	}
}

func TestErrorCodeR040GuestHeaderTimeout(t *testing.T) {
	p := newTunnelProxy(t, http.StatusOK)
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		conn, stream, err := w.(http.Hijacker).Hijack()
		if err != nil {
			t.Error(err)
			return
		}
		defer conn.Close()
		_, _ = stream.WriteString("HTTP/1.1 200 Connection Established\r\n\r\n")
		_ = stream.Flush()
		if _, err := http.ReadRequest(stream.Reader); err == nil {
			// Wait for the proxy to close its timed-out HTTP connection.
			_, _ = stream.ReadByte()
		}
	}))
	t.Cleanup(upstream.Close)
	if err := p.boxRunnerCache.Set(context.Background(), wakeTestBoxID, RunnerInfo{ApiUrl: upstream.URL}, time.Minute); err != nil {
		t.Fatal(err)
	}
	transport := p.newGuestPortTransport()
	transport.ResponseHeaderTimeout = 25 * time.Millisecond
	p.guestPortTransport = transport
	checkPreviewError(t, proxyErrorRequest(p, httptest.NewRequest(http.MethodGet, privateTestURL, nil)), 504, "timeout")
}

func TestErrorCodeR041EntryRefusals(t *testing.T) {
	for _, tc := range []struct {
		name   string
		status int
		code   string
	}{
		{"malformed encoded Box ID", 400, "invalid_argument"},
		{"out-of-range port", 400, "invalid_argument"},
		{"missing credential", 401, "unauthenticated"},
		{"inbound disabled", 403, "permission_denied"},
		{"undeclared tunnel", 404, "not_found"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			for _, method := range []string{http.MethodGet, http.MethodConnect} {
				t.Run(method, func(t *testing.T) {
					p, _ := privateAuthProxy(t)
					r := previewRequest(method)
					switch tc.name {
					case "malformed encoded Box ID":
						r.Host = "3000-d-invalid.proxy.test"
					case "out-of-range port":
						r.Host = "70000-d-416243644566313233343536.proxy.test"
					case "inbound disabled":
						if err := p.boxInboundCache.Set(context.Background(), wakeTestBoxID, false, time.Minute); err != nil {
							t.Fatal(err)
						}
					case "undeclared tunnel":
						p = newTunnelProxy(t, http.StatusNotFound)
					}
					checkPreviewError(t, proxyErrorRequest(p, r), tc.status, tc.code)
				})
			}
		})
	}
}

func TestErrorCodeR043TunnelSessionEncoding(t *testing.T) {
	p, grant := privateAuthProxy(t)
	grant.ID = strings.Repeat("x", 3300)
	r := httptest.NewRequest(http.MethodGet, privateTestURL, nil)
	r.Header.Set(accessTokenHeader, privateTestToken)
	checkPreviewError(t, proxyErrorRequest(p, r), 500, "internal")
}

func TestErrorCodeR045UnreadableInboundMode(t *testing.T) {
	for _, tc := range []struct {
		name, body string
		readErr    error
		status     int
		code       string
	}{
		{name: "empty", status: 502, code: "upstream_unavailable"},
		{name: "unknown", body: `"private"`, status: 502, code: "upstream_unavailable"},
		{name: "malformed", body: `"enabled`, status: 502, code: "upstream_unavailable"},
		{name: "body read", readErr: io.ErrUnexpectedEOF, status: 502, code: "upstream_unavailable"},
		{name: "body timeout", readErr: context.DeadlineExceeded, status: 504, code: "timeout"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			p := newTunnelProxy(t, http.StatusOK)
			p.boxInboundCache = common_cache.NewMapCache[bool](context.Background())
			p.apiclient.GetConfig().HTTPClient = &http.Client{Transport: previewRoundTripper(func(*http.Request) (*http.Response, error) {
				var reader io.Reader = strings.NewReader(tc.body)
				if tc.readErr != nil {
					reader = invalidInboundBody{tc.readErr}
				}
				return &http.Response{StatusCode: 200, Body: io.NopCloser(reader)}, nil
			})}
			for _, method := range []string{http.MethodGet, http.MethodConnect} {
				t.Run(method, func(t *testing.T) {
					checkPreviewError(t, proxyErrorRequest(p, previewRequest(method)), tc.status, tc.code)
				})
			}
		})
	}
}

type invalidInboundBody struct{ err error }

func (b invalidInboundBody) Read([]byte) (int, error) { return 0, b.err }

func TestErrorCodeR032EnsureReadyTransportFailure(t *testing.T) {
	p := newTunnelProxy(t, http.StatusOK)
	p.apiclient.GetConfig().HTTPClient = &http.Client{Transport: previewRoundTripper(func(*http.Request) (*http.Response, error) {
		return nil, errors.New("ensure-ready connection lost")
	})}
	err := p.requestEnsureReady(context.Background(), wakeTestBoxID)
	failure := guestDialFailure(make(http.Header), err)
	if failure.StatusCode != 503 || failure.Code != "upstream_unavailable" {
		t.Fatalf("response = %d %s, want 503 upstream_unavailable", failure.StatusCode, failure.Code)
	}
}

func TestErrorCodeR044ProxyAbortsFailedConnect(t *testing.T) {
	runner := newFakeRunner(t)
	runner.start()
	p := newWakeTestProxy(t, runner, newFakeAPI(t, runner, http.StatusNoContent))
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		p.handleTunnelConnect(failedPreviewHijacker{w}, r)
	}))
	t.Cleanup(server.Close)
	request, err := http.NewRequest(http.MethodConnect, server.URL, nil)
	if err != nil {
		t.Fatal(err)
	}
	request.Host = previewRequest(http.MethodConnect).Host
	response, err := server.Client().Do(request)
	if err == nil {
		response.Body.Close()
		t.Fatalf("failed CONNECT returned HTTP %d", response.StatusCode)
	}
	if !errors.Is(err, io.EOF) {
		t.Fatalf("failed CONNECT transport error = %v, want EOF", err)
	}
}

type failedPreviewHijacker struct{ http.ResponseWriter }

func (failedPreviewHijacker) Hijack() (net.Conn, *bufio.ReadWriter, error) {
	return nil, nil, io.ErrClosedPipe
}
