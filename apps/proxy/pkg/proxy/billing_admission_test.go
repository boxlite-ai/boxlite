// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package proxy

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"net/http/httputil"
	"net/url"
	"os"
	"strings"
	"sync"
	"testing"
	"time"

	apiclient "github.com/boxlite-ai/boxlite/libs/api-client-go"
	commonerrors "github.com/boxlite-ai/common-go/pkg/errors"
	"github.com/gin-gonic/gin"
)

func TestBillingSnapshotRefreshRetainsLastGoodMembership(t *testing.T) {
	var status int
	var version, body, wantETag string
	api := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/api/internal/box-billing/negative-organizations" || r.Header.Get("Authorization") != "Bearer service" || r.Header.Get("If-None-Match") != wantETag {
			t.Errorf("unexpected snapshot request %s etag=%q", r.URL.Path, r.Header.Get("If-None-Match"))
		}
		w.Header().Set("ETag", `"`+version+`"`)
		w.WriteHeader(status)
		io.WriteString(w, body)
	}))
	defer api.Close()
	config := apiclient.NewConfiguration()
	config.Servers[0].URL = api.URL + "/api"
	config.AddDefaultHeader("Authorization", "Bearer service")
	proxy := &Proxy{apiclient: apiclient.NewAPIClient(config)}
	for _, step := range []struct {
		status              int
		version, body, etag string
		ok, blocked         bool
	}{
		{503, "", "", "", false, false},
		{200, "v1", `{"version":"v1","negativeOrganizationIds":["org-A"]}`, "", true, true},
		{304, "v1", "", `"v1"`, true, true},
		{200, "v2", `{"version":"other","negativeOrganizationIds":[]}`, `"v1"`, false, true},
		{200, "v2", `{"version":"v2"}`, `"v1"`, false, true},
		{503, "", "", `"v1"`, false, true},
		{200, "v2", `{"version":"v2","negativeOrganizationIds":[]}`, `"v1"`, true, false},
	} {
		status, version, body, wantETag = step.status, step.version, step.body, step.etag
		before := proxy.billing.snapshotStatus()
		err := proxy.refreshBilling(context.Background())
		after := proxy.billing.snapshotStatus()
		if step.ok {
			if after["version"] != version || (before != nil && !after["readAt"].(time.Time).After(before["readAt"].(time.Time))) {
				t.Fatalf("successful snapshot read was not reported: %v -> %v", before, after)
			}
		} else if after["version"] != before["version"] || after["readAt"] != before["readAt"] {
			t.Fatalf("failed read changed snapshot status: %v -> %v", before, after)
		}
		if (err == nil) != step.ok || (proxy.billing.check("org-A") != nil) != step.blocked || proxy.billing.check("org-B") != nil {
			t.Fatalf("step %+v: error=%v", step, err)
		}
	}
}

// A real Proxy polling loop used by the multi-process Commerce/API acceptance run.
func TestBillingSnapshotConvergenceProbe(t *testing.T) {
	endpoint := os.Getenv("BOXLITE_BILLING_PROBE_API")
	if endpoint == "" {
		t.Skip("requires a running Cloud API")
	}
	duration, err := time.ParseDuration(os.Getenv("BOXLITE_BILLING_PROBE_DURATION"))
	if err != nil {
		t.Fatal(err)
	}
	orgs := strings.Split(os.Getenv("BOXLITE_BILLING_PROBE_ORGS"), ",")
	cloud, err := url.Parse(endpoint)
	if err != nil {
		t.Fatal(err)
	}
	snapshot := httputil.NewSingleHostReverseProxy(cloud)
	boxes := make([]string, len(orgs))
	runner := newFakeRunner(t)
	runner.start()
	mux := http.NewServeMux()
	mux.Handle("GET /internal/box-billing/negative-organizations", snapshot)
	for i, org := range orgs {
		box := fmt.Sprintf("Box%09d", i)
		boxes[i] = box
		mux.HandleFunc("POST /preview/"+box+"/tunnels/3000/access", func(w http.ResponseWriter, r *http.Request) {
			var proof struct{ Token string }
			if json.NewDecoder(r.Body).Decode(&proof) != nil || proof.Token != privateTestToken {
				w.WriteHeader(http.StatusForbidden)
				return
			}
			_ = json.NewEncoder(w).Encode(tunnelAccessGrant{tunnelGrant{ID: "private-" + box, BoxID: box, Port: 3000, Generation: 1}, boxBillingOwner{OrganizationID: org}})
		})
	}
	mux.HandleFunc("POST /box/{id}/last-activity", func(w http.ResponseWriter, _ *http.Request) { w.WriteHeader(http.StatusCreated) })
	api := httptest.NewServer(mux)
	defer api.Close()
	proxy := newWakeTestProxy(t, runner, &fakeAPI{server: api})
	proxy.config.ProxyApiKey = "probe-session-signing-key"
	proxy.apiclient.GetConfig().AddDefaultHeader("Authorization", "Bearer "+os.Getenv("BOXLITE_BILLING_PROBE_TOKEN"))
	for _, box := range boxes {
		if err := proxy.boxRunnerCache.Set(context.Background(), box, RunnerInfo{ApiUrl: "http://" + runner.listener.Addr().String(), ApiKey: "runner-key"}, duration); err != nil {
			t.Fatal(err)
		}
		if err := proxy.boxInboundCache.Set(context.Background(), box, true, duration); err != nil {
			t.Fatal(err)
		}
	}
	router := gin.New()
	router.Use(commonerrors.NewErrorMiddleware(func(_ *gin.Context, err error) commonerrors.ErrorResponse {
		return commonerrors.ErrorResponse{StatusCode: 500, Message: err.Error()}
	}))
	router.Use(func(c *gin.Context) { defer stopActivityPoll(c); c.Next() })
	router.Any("/*path", proxy.handleHTTP)
	edge := httptest.NewServer(sanitizeTunnelRequests(router))
	defer edge.Close()
	fmt.Println("BILLING_VISITOR_URL " + edge.URL)
	ctx, cancel := context.WithTimeout(context.Background(), duration)
	defer cancel()
	go proxy.pollBilling(ctx)
	seen := "unobserved"
	tick := time.NewTicker(10 * time.Millisecond)
	defer tick.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-tick.C:
			proxy.billing.mu.RLock()
			version := proxy.billing.version
			blocked := []string{}
			for _, org := range orgs {
				if proxy.billing.blocked[org] {
					blocked = append(blocked, org)
				}
			}
			proxy.billing.mu.RUnlock()
			if version == seen {
				continue
			}
			seen = version
			statuses := []int{}
			for _, box := range boxes {
				r, err := http.NewRequestWithContext(ctx, http.MethodGet, edge.URL+"/", nil)
				if err != nil {
					t.Fatal(err)
				}
				r.Host = "3000-"+box+".proxy.test"
				r.Header.Set(accessTokenHeader, privateTestToken)
				response, err := edge.Client().Do(r)
				if err != nil {
					t.Fatal(err)
				}
				body, err := io.ReadAll(response.Body)
				response.Body.Close()
				if err != nil || (response.StatusCode == 200 && string(body) != "guest-ok") || (response.StatusCode == 403 && !strings.Contains(string(body), "insufficient_balance")) || (response.StatusCode != 200 && response.StatusCode != 403) {
					t.Fatalf("unexpected guest response %d %q: %v", response.StatusCode, body, err)
				}
				statuses = append(statuses, response.StatusCode)
			}
			line, err := json.Marshal(map[string]any{"timestamp": time.Now().UnixMilli(), "version": version, "blocked": blocked, "statuses": statuses})
			if err != nil {
				t.Fatal(err)
			}
			fmt.Println("BILLING_PROBE " + string(line))
		}
	}
}

func TestBillingRefusesBeforeActivityOrDialAfterAccess(t *testing.T) {
	for _, tc := range []struct {
		name, host     string
		access, status int
	}{
		{"generated", "3000-AbCdEf123456.proxy.test", 200, 403},
		{"private", "3000-AbCdEf123456.proxy.test", 403, 401},
		{"domain", "public.site.test", 200, 403},
	} {
		for _, method := range []string{"GET", "CONNECT"} {
			t.Run(tc.name+method, func(t *testing.T) {
				p := newTunnelProxy(t, tc.access)
				if tc.name == "domain" {
					p, _ = newAppDomainProxy(t, tc.access)
				}
				p.billing.replace("1", map[string]bool{"org-1": true})
				// Any renewal or runner lookup hits these nil dependencies.
				p.boxLastActivityUpdateCache = nil
				p.boxRunnerCache = nil
				target, path := "http://"+tc.host+"/?secret=hidden", "/"
				if method == "CONNECT" {
					target, path = tc.host, ""
				}
				r := httptest.NewRequest(method, target, nil)
				r.Header.Set("X-BoxLite-Owner-Organization", "other")
				r.Header.Set("Connection", "Upgrade")
				r.Header.Set("Upgrade", "websocket")
				router := gin.New()
				router.Use(commonerrors.NewErrorMiddleware(func(_ *gin.Context, _ error) commonerrors.ErrorResponse {
					return commonerrors.ErrorResponse{StatusCode: 500}
				}))
				router.Any("/*path", p.handleHTTP)
				w := httptest.NewRecorder()
				sanitizeTunnelRequests(connectAwareHandler(http.HandlerFunc(p.handleTunnelConnect), router, &sync.WaitGroup{})).ServeHTTP(w, r)
				if w.Result().StatusCode != tc.status {
					t.Fatalf("status=%d body=%s", w.Code, w.Body.String())
				}
				if tc.status == 403 {
					var e commonerrors.ErrorResponse
					if err := json.Unmarshal(w.Body.Bytes(), &e); err != nil || e.Code != "insufficient_balance" || e.StatusCode != 403 || e.Message != "Insufficient balance. Top up your organization to continue." || e.Timestamp.IsZero() || e.Path != path || e.Method != method {
						t.Fatalf("error=%+v decode=%v", e, err)
					}
				}
			})
		}
	}
}

func TestBillingRefreshClosesConnectedTunnelAndWebSocket(t *testing.T) {
	runner := newFakeRunner(t)
	runner.start()
	api := newFakeAPI(t, runner, 204)
	p := newWakeTestProxy(t, runner, api)
	// The same HTTP upgrade supported by httputil.ReverseProxy carries WebSocket frames.
	guest := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		c, rw, err := w.(http.Hijacker).Hijack()
		if err != nil {
			return
		}
		defer c.Close()
		fmt.Fprint(rw, "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n")
		rw.Flush()
		io.Copy(c, rw)
	}))
	defer guest.Close()
	p.guestPortTransport.DialContext = func(ctx context.Context, network, address string) (net.Conn, error) {
		return (&net.Dialer{}).DialContext(ctx, network, guest.Listener.Addr().String())
	}
	router := gin.New()
	router.Use(func(c *gin.Context) { defer stopActivityPoll(c); c.Next() })
	router.Any("/*path", p.handleHTTP)
	edge := httptest.NewServer(connectAwareHandler(http.HandlerFunc(p.handleTunnelConnect), router, &sync.WaitGroup{}))
	defer edge.Close()
	for _, method := range []string{"CONNECT", "GET"} {
		t.Run(method, func(t *testing.T) {
			p.billing.replace("ok", nil)
			c, err := net.DialTimeout("tcp", edge.Listener.Addr().String(), time.Second)
			if err != nil {
				t.Fatal(err)
			}
			defer c.Close()
			c.SetDeadline(time.Now().Add(3 * time.Second))
			host := "3000-AbCdEf123456.proxy.test"
			if method == "CONNECT" {
				fmt.Fprintf(c, "CONNECT %s HTTP/1.1\r\nHost: %s\r\n\r\n", host, host)
			} else {
				fmt.Fprintf(c, "GET / HTTP/1.1\r\nHost: %s\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n", host)
			}
			r := bufio.NewReader(c)
			res, err := http.ReadResponse(r, &http.Request{Method: method})
			if err != nil {
				t.Fatal(err)
			}
			if method == "GET" && res.StatusCode != 101 || method == "CONNECT" && res.StatusCode != 200 {
				t.Fatalf("unexpected handshake %d", res.StatusCode)
			}
			p.billing.replace("other", map[string]bool{"org-B": true})
			if method == "GET" {
				fmt.Fprint(c, "ping\n")
				got, err := r.ReadString('\n')
				if err != nil || got != "ping\n" {
					t.Fatalf("healthy stream %q: %v", got, err)
				}
			}
			p.billing.replace("blocked", map[string]bool{"org-1": true})
			if _, err := r.ReadByte(); err != io.EOF {
				t.Fatalf("stream remained open: %v", err)
			}
		})
	}
}
