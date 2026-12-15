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
	"testing/iotest"
	"time"

	common_cache "github.com/boxlite-ai/common-go/pkg/cache"
	common_errors "github.com/boxlite-ai/common-go/pkg/errors"
)

const connectAuthority = "3000-d-416243644566313233343536.proxy.test:443"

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
	endpoint := &p.apiclient.GetConfig().Servers[0]
	previous := endpoint.URL
	endpoint.URL = server.URL
	t.Cleanup(func() { endpoint.URL = previous })
}

func apiFailure(w http.ResponseWriter, status int, code, message string) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	_ = json.NewEncoder(w).Encode(common_errors.ErrorResponse{StatusCode: status, Code: code, Message: message})
}

func serveTunnelGrant(w http.ResponseWriter) {
	grant := tunnelGrant{ID: "tunnel", BoxID: wakeTestBoxID, Port: 3000, IsPublic: true, Generation: 1}
	_ = json.NewEncoder(w).Encode(tunnelAccessGrant{grant, boxBillingOwner{OrganizationID: "org"}})
}

func TestInboundAndMissingBoxErrors(t *testing.T) {
	for _, tc := range []struct {
		name       string
		apiStatus  int
		apiCode    string
		wantStatus int
		wantCode   string
	}{
		{"missing box", 404, "not_found", 404, "not_found"},
		{"inbound credential", 401, "unauthenticated", 503, "upstream_unavailable"},
		{"runner credential", 403, "permission_denied", 503, "upstream_unavailable"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			p := newTunnelProxy(t, http.StatusOK)
			if tc.name == "runner credential" {
				p.guestPortTransport = p.newGuestPortTransport()
				p.boxRunnerCache = common_cache.NewMapCache[RunnerInfo](t.Context())
			} else {
				p.boxInboundCache = common_cache.NewMapCache[bool](t.Context())
			}
			apiFixture(t, p, func(w http.ResponseWriter, r *http.Request) {
				if strings.HasSuffix(r.URL.Path, "/tunnels/3000/access") {
					serveTunnelGrant(w)
					return
				}
				apiFailure(w, tc.apiStatus, tc.apiCode, tc.name)
			})
			checkPreviewError(t, previewGet(t, p), tc.wantStatus, tc.wantCode)
		})
	}
}

func setWakeBudget(t *testing.T, budget time.Duration) {
	t.Helper()
	previous := guestWakeBudget
	guestWakeBudget = budget
	t.Cleanup(func() { guestWakeBudget = previous })
}

func newReadinessProxy(t *testing.T, ensureReady http.HandlerFunc) (*Proxy, *fakeRunner) {
	t.Helper()
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case strings.HasSuffix(r.URL.Path, "/ensure-ready"):
			ensureReady(w, r)
		case strings.HasSuffix(r.URL.Path, "/tunnels/3000/access"):
			serveTunnelGrant(w)
		default:
			w.WriteHeader(http.StatusNoContent)
		}
	}))
	t.Cleanup(server.Close)
	runner := newFakeRunner(t)
	return newWakeTestProxy(t, runner, &fakeAPI{server: server}), runner
}

func TestWakeFailureMappings(t *testing.T) {
	setWakeBudget(t, 600*time.Millisecond)

	for _, tc := range []struct {
		name       string
		apiStatus  int
		apiCode    string
		wantStatus int
		wantCode   string
	}{
		{"legacy engine status", 400, "engine_unavailable", 503, "engine_unavailable"},
		{"image", 422, "image_pull_failed", 422, "image_pull_failed"},
		{"quota", 429, "resource_exhausted", 429, "resource_exhausted"},
		{"internal", 500, "internal", 500, "internal"},
		{"engine unavailable", 503, "engine_unavailable", 503, "engine_unavailable"},
		{"readiness timeout", 408, "timeout", 408, "timeout"},
		{"Proxy credentials required", 403, "permission_denied", 503, "upstream_unavailable"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			p, runner := newReadinessProxy(t, func(w http.ResponseWriter, _ *http.Request) {
				w.Header().Set("Content-Type", "application/json")
				w.Header().Set("Retry-After", "7")
				w.WriteHeader(tc.apiStatus)
				_ = json.NewEncoder(w).Encode(common_errors.ErrorResponse{
					Code: tc.apiCode, Message: tc.name, BoxID: wakeTestBoxID, JobStatus: "FAILED",
				})
			})
			response := previewGet(t, p)
			if (tc.apiStatus == 422 || tc.apiStatus == 429) && runner.notRunningHit.Load() < 2 {
				t.Fatal("did not poll after readiness failure")
			}
			checkPreviewError(t, response, tc.wantStatus, tc.wantCode)
			var body common_errors.ErrorResponse
			if err := json.Unmarshal([]byte(response.Body), &body); err != nil {
				t.Fatal(err)
			}
			if tc.wantCode == "upstream_unavailable" {
				if body.Message == tc.name || response.Header.Get("Retry-After") != "" {
					t.Fatalf("proxy credential rejection leaked upstream details: %s", response.Body)
				}
				return
			}
			if body.BoxID != wakeTestBoxID || body.JobStatus != "FAILED" || response.Header.Get("Retry-After") != "7" {
				t.Fatalf("lost readiness details: %s %s", response.Header, response.Body)
			}
		})
	}
}

func TestWakeConflictWithoutCode(t *testing.T) {
	p := newTunnelProxy(t, http.StatusOK)
	apiFixture(t, p, func(w http.ResponseWriter, _ *http.Request) { w.WriteHeader(http.StatusConflict) })
	var failure *common_errors.CustomError
	if err := p.requestEnsureReady(t.Context(), wakeTestBoxID); !errors.As(err, &failure) || failure.Code != "invalid_state" {
		t.Fatalf("expected invalid_state, got %+v", failure)
	}
}

func TestHiddenBoxConnect(t *testing.T) {
	p, _ := privateAuthProxy(t)
	r := httptest.NewRequest(http.MethodConnect, connectAuthority, nil)
	r.Header.Set(platformAuthorizationHeader, "Bearer other-organization-key")
	w := httptest.NewRecorder()
	p.handleTunnelConnect(w, r)
	checkPreviewError(t, previewResponse{Code: w.Code, Header: w.Header(), Body: w.Body.String()}, 404, "not_found")
	if got := w.Result().Header.Get("X-BoxLite-Error-Code"); got != "not_found" {
		t.Fatalf("CONNECT refusal header = %q", got)
	}
}

func TestGuestHeaderTimeout(t *testing.T) {
	p := newTunnelProxy(t, http.StatusOK)
	guest := httptest.NewServer(http.HandlerFunc(func(_ http.ResponseWriter, r *http.Request) {
		<-r.Context().Done()
	}))
	t.Cleanup(guest.Close)
	p.guestPortTransport = &http.Transport{
		DialContext: func(ctx context.Context, _, _ string) (net.Conn, error) {
			return (&net.Dialer{}).DialContext(ctx, "tcp", guest.Listener.Addr().String())
		},
		ResponseHeaderTimeout: 25 * time.Millisecond,
	}
	checkPreviewError(t, previewGet(t, p), 504, "timeout")
}

func TestUnreadableInbound(t *testing.T) {
	for _, tc := range []struct {
		name   string
		body   io.Reader
		status int
		code   string
	}{
		{"unknown mode", strings.NewReader(`"private"`), 502, "upstream_unavailable"},
		{"malformed json", strings.NewReader(`"invalid`), 502, "upstream_unavailable"},
		{"body read error", iotest.ErrReader(io.ErrUnexpectedEOF), 502, "upstream_unavailable"},
		{"body timeout", iotest.ErrReader(context.DeadlineExceeded), 504, "timeout"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			p := newTunnelProxy(t, http.StatusOK)
			p.boxInboundCache = common_cache.NewMapCache[bool](t.Context())
			p.apiclient.GetConfig().HTTPClient = &http.Client{Transport: previewRoundTripper(func(*http.Request) (*http.Response, error) {
				return &http.Response{StatusCode: 200, Body: io.NopCloser(tc.body)}, nil
			})}
			checkPreviewError(t, previewGet(t, p), tc.status, tc.code)
		})
	}
}

type failedPreviewHijacker struct{ http.ResponseWriter }

func (failedPreviewHijacker) Hijack() (net.Conn, *bufio.ReadWriter, error) {
	return nil, nil, io.ErrClosedPipe
}

func TestProxyAbortsFailedConnect(t *testing.T) {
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
	request.Host = connectAuthority
	response, err := server.Client().Do(request)
	if err == nil {
		response.Body.Close()
		t.Fatalf("failed CONNECT returned HTTP %d", response.StatusCode)
	}
	if !errors.Is(err, io.EOF) {
		t.Fatalf("failed CONNECT transport error = %v, want EOF", err)
	}
}

func TestReadinessRecordedFailureSurvivesPolling(t *testing.T) {
	setWakeBudget(t, 600*time.Millisecond)
	for _, tc := range []struct {
		name       string
		status     int
		payload    string
		wantStatus int
		wantCode   string
	}{
		{
			name:       "recorded engine failure",
			status:     http.StatusServiceUnavailable,
			payload:    `{"code":"engine_unavailable","boxId":"box","recoverable":false}`,
			wantStatus: http.StatusServiceUnavailable,
			wantCode:   "engine_unavailable",
		},
		{
			name:       "box unknown state",
			status:     http.StatusServiceUnavailable,
			payload:    `{"code":"upstream_unavailable","boxId":"box","message":"Box box cannot be resumed (state: unknown)"}`,
			wantStatus: http.StatusServiceUnavailable,
			wantCode:   "upstream_unavailable",
		},
		{
			name:       "typed internal failure",
			status:     http.StatusInternalServerError,
			payload:    `{"code":"internal","message":"Organization for Box box not found"}`,
			wantStatus: http.StatusInternalServerError,
			wantCode:   "internal",
		},
		{
			name:       "typed config error",
			status:     http.StatusInternalServerError,
			payload:    `{"code":"config_error","message":"runner configuration invalid"}`,
			wantStatus: http.StatusInternalServerError,
			wantCode:   "config_error",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				if strings.HasSuffix(r.URL.Path, "/ensure-ready") {
					w.WriteHeader(tc.status)
					_, _ = w.Write([]byte(tc.payload))
					return
				}
				serveTunnelGrant(w)
			}))
			t.Cleanup(server.Close)
			runner := newFakeRunner(t)
			response := previewGet(t, newWakeTestProxy(t, runner, &fakeAPI{server: server}))
			assertErrorResponse(t, response, tc.wantStatus, tc.wantCode)
			if hits := runner.notRunningHit.Load(); hits < 2 {
				t.Fatalf("recorded readiness error stopped polling after %d dials", hits)
			}
			if response.Header.Get("Retry-After") != "" {
				t.Fatalf("Retry-After = %q on recorded failure, want empty", response.Header.Get("Retry-After"))
			}
		})
	}
}

func TestReadinessSharesWakeDeadline(t *testing.T) {
	p, _ := newReadinessProxy(t, nil)
	deadline := time.Now().Add(guestWakeBudget)
	var observed time.Time
	transport := previewRoundTripper(func(req *http.Request) (*http.Response, error) {
		observed, _ = req.Context().Deadline()
		return &http.Response{StatusCode: http.StatusNoContent, Body: http.NoBody}, nil
	})
	p.apiclient.GetConfig().HTTPClient = &http.Client{Transport: transport}
	if err := p.wakeBox(context.Background(), wakeTestBoxID, deadline); err != nil {
		t.Fatal(err)
	}
	if !observed.Equal(deadline) {
		t.Fatalf("readiness deadline = %v, want wake deadline %v", observed, deadline)
	}
}

func TestReadinessTimeoutKeepsItsCause(t *testing.T) {
	setWakeBudget(t, 200*time.Millisecond)
	p, _ := newReadinessProxy(t, func(w http.ResponseWriter, r *http.Request) {
		<-r.Context().Done() // the API answers no sooner than the budget ends
	})

	response := previewGet(t, p)

	assertErrorResponse(t, response, http.StatusGatewayTimeout, "timeout")
	if got := response.Header.Get("Retry-After"); got != boxStartingRetryAfter {
		t.Fatalf("Retry-After = %q, want %q", got, boxStartingRetryAfter)
	}
}

// Hide the proxy credential details for both statuses. Only 403 stops polling.
func TestReadinessProxyCredentialRefusalUsesStatusForPolling(t *testing.T) {
	setWakeBudget(t, 600*time.Millisecond)
	for _, status := range []int{http.StatusUnauthorized, http.StatusForbidden} {
		t.Run(http.StatusText(status), func(t *testing.T) {
			p, runner := newReadinessProxy(t, func(w http.ResponseWriter, _ *http.Request) {
				w.Header().Set("Retry-After", "7")
				apiFailure(w, status, "unauthenticated", "Proxy credentials required")
			})

			response := previewGet(t, p)

			assertErrorResponse(t, response, http.StatusServiceUnavailable, "upstream_unavailable")
			if hits := runner.notRunningHit.Load(); (hits == 1) != (status == http.StatusForbidden) {
				t.Fatalf("runner dials = %d after status %d", hits, status)
			}
			var body struct{ Message string }
			if err := json.Unmarshal([]byte(response.Body), &body); err != nil {
				t.Fatal(err)
			}
			if body.Message != "box readiness unavailable" || response.Header.Get("Retry-After") != "" {
				t.Fatalf("proxy credential refusal leaked upstream details: %s %s", response.Header, response.Body)
			}
		})
	}
}

// A readiness failure reaches the visitor with the API's classification and the
// Box details it carries, over HTTP and CONNECT and across a body longer than
// 4 KiB.
func TestReadinessFailureForwardsBoxDetails(t *testing.T) {
	setWakeBudget(t, 600*time.Millisecond)
	recoverable := true
	reason := strings.Repeat("layer digest mismatch; ", 200)
	p, runner := newReadinessProxy(t, func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("Retry-After", "7")
		w.WriteHeader(http.StatusRequestTimeout)
		_ = json.NewEncoder(w).Encode(common_errors.ErrorResponse{
			StatusCode:  http.StatusRequestTimeout,
			Message:     "Timed out waiting for box: " + reason,
			Code:        "timeout",
			BoxID:       wakeTestBoxID,
			Recoverable: &recoverable,
			Progress:    json.RawMessage(`{"phase":"PREPARING_IMAGE","retryAfterMs":3000}`),
		})
	})
	check := func(t *testing.T, response previewResponse) {
		t.Helper()
		assertErrorResponse(t, response, http.StatusRequestTimeout, "timeout")
		var body common_errors.ErrorResponse
		if err := json.Unmarshal([]byte(response.Body), &body); err != nil {
			t.Fatal(err)
		}
		var progress struct {
			Phase        string `json:"phase"`
			RetryAfterMs int    `json:"retryAfterMs"`
		}
		if err := json.Unmarshal(body.Progress, &progress); err != nil {
			t.Fatal(err)
		}
		if !strings.HasSuffix(body.Message, reason) || body.BoxID != wakeTestBoxID || body.Recoverable == nil || !*body.Recoverable ||
			progress.Phase != "PREPARING_IMAGE" || progress.RetryAfterMs != 3000 || response.Header.Get("Retry-After") != "7" {
			t.Fatalf("lost readiness details: %s %s", response.Header, response.Body)
		}
	}

	check(t, previewGet(t, p))
	if hits := runner.notRunningHit.Load(); hits < 2 {
		t.Fatalf("runner dials = %d, want polling after 408", hits)
	}

	request := httptest.NewRequest(http.MethodConnect, "http://proxy.test", nil)
	request.Host = connectAuthority
	response := httptest.NewRecorder()
	p.handleTunnelConnect(response, request)
	check(t, previewResponse{Code: response.Code, Header: response.Header(), Body: response.Body.String()})
}

// A readiness error body exceeding apiErrorReadLimit is bounded and falls back
// cleanly to HTTP-status classification.
func TestReadinessOversizedErrorBodyFallsBackToStatus(t *testing.T) {
	setWakeBudget(t, 200*time.Millisecond)
	oversized := strings.Repeat("x", apiErrorReadLimit+1024)
	for _, tc := range []struct {
		name       string
		status     int
		wantStatus int
		wantCode   string
	}{
		{"unclassified 422", http.StatusUnprocessableEntity, http.StatusUnprocessableEntity, "invalid_argument"},
		{"unclassified 503", http.StatusServiceUnavailable, http.StatusServiceUnavailable, "upstream_unavailable"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				if strings.HasSuffix(r.URL.Path, "/ensure-ready") {
					w.WriteHeader(tc.status)
					_ = json.NewEncoder(w).Encode(common_errors.ErrorResponse{
						StatusCode: tc.status,
						Message:    oversized,
						Code:       "image_pull_failed",
						BoxID:      wakeTestBoxID,
					})
					return
				}
				serveTunnelGrant(w)
			}))
			t.Cleanup(server.Close)
			runner := newFakeRunner(t)
			response := previewGet(t, newWakeTestProxy(t, runner, &fakeAPI{server: server}))
			assertErrorResponse(t, response, tc.wantStatus, tc.wantCode)
		})
	}
}

func TestWakeLateSuccessOverridesTypedFailure(t *testing.T) {
	for _, status := range []int{401, 408, 422, 429, 500, 503} {
		t.Run(http.StatusText(status), func(t *testing.T) {
			runner := newFakeRunner(t)
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				if !strings.HasSuffix(r.URL.Path, "/ensure-ready") {
					serveTunnelGrant(w)
					return
				}
				runner.start()
				w.WriteHeader(status)
				_, _ = io.WriteString(w, `{"code":"engine_unavailable","boxId":"box"}`)
			}))
			t.Cleanup(server.Close)
			p := newWakeTestProxy(t, runner, &fakeAPI{server: server})
			if response := previewGet(t, p); response.Code != http.StatusOK || response.Body != "guest-ok" {
				t.Fatalf("late success lost after %d: %+v", status, response)
			}
		})
	}
}

func TestInboundRefusalKeepsNegativeCache(t *testing.T) {
	for _, status := range []int{400, 401, 403, 404, 422} {
		t.Run(http.StatusText(status), func(t *testing.T) {
			p := newTunnelProxy(t, http.StatusOK)
			p.boxInboundCache = common_cache.NewMapCache[bool](t.Context())
			checks := 0
			apiFixture(t, p, func(w http.ResponseWriter, _ *http.Request) {
				checks++
				apiFailure(w, status, "not_found", "missing")
			})
			if _, err := p.getBoxInboundEnabled(t.Context(), wakeTestBoxID); err == nil {
				t.Fatal("missing first refusal")
			}
			enabled, err := p.getBoxInboundEnabled(t.Context(), wakeTestBoxID)
			if checks != 1 || err != nil || enabled == nil || *enabled {
				t.Fatalf("cached refusal = %v, %v after %d calls", enabled, err, checks)
			}
		})
	}
}

func TestReadinessWireStatusControlsPolling(t *testing.T) {
	setWakeBudget(t, 200*time.Millisecond)
	for _, tc := range []struct {
		wire   int
		code   string
		public int
		poll   bool
	}{
		{400, "upstream_unavailable", 503, false},
		{400, "image_pull_failed", 422, false},
		{404, "internal", 500, false},
		{404, "engine_unavailable", 503, false},
		{408, "invalid_state", 409, true},
	} {
		t.Run(tc.code, func(t *testing.T) {
			p, runner := newReadinessProxy(t, func(w http.ResponseWriter, _ *http.Request) {
				apiFailure(w, tc.wire, tc.code, "cannot resume")
			})
			checkPreviewError(t, previewGet(t, p), tc.public, tc.code)
			if dials := runner.notRunningHit.Load(); (dials > 1) != tc.poll {
				t.Fatalf("wire status %d made %d dials, want poll=%t", tc.wire, dials, tc.poll)
			}
		})
	}
}
