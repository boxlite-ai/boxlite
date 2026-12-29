package main

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"sync/atomic"
	"testing"
	"time"
)

func replacePolicy(t *testing.T, tap *guestTap, body string, wantStatus int) {
	t.Helper()
	response := httptest.NewRecorder()
	tap.policy.ServeHTTP(response, httptest.NewRequest(http.MethodPut, "/network/outbound", strings.NewReader(body)))
	if response.Code != wantStatus {
		t.Fatalf("policy response %d: %s", response.Code, response.Body)
	}
}

func TestOutboundPolicyRejectsConditionalHeaders(t *testing.T) {
	for _, key := range []string{"If-Match", "X-Boxlite-Outbound-Revision"} {
		for _, values := range [][]string{{""}, {"*"}, {"old"}, {"old", "new"}} {
			t.Run(key+"/"+strings.Join(values, ","), func(t *testing.T) {
				tap := startNetwork(t, []string{"initial.example.org"})
				req := httptest.NewRequest(http.MethodPut, "/network/outbound", strings.NewReader(`{"mode":"disabled"}`))
				for _, value := range values {
					req.Header.Add(key, value)
				}
				w := httptest.NewRecorder()
				tap.policy.ServeHTTP(w, req)
				if w.Code != http.StatusBadRequest {
					t.Errorf("conditional replacement returned %d", w.Code)
				}
				get := httptest.NewRecorder()
				tap.policy.ServeHTTP(get, httptest.NewRequest(http.MethodGet, "/network/outbound", nil))
				if get.Code != http.StatusOK || !strings.Contains(get.Body.String(), "initial.example.org") {
					t.Errorf("policy changed: %s", get.Body)
				}
			})
		}
	}
}

func TestOutboundPolicySharedContract(t *testing.T) {
	data, err := os.ReadFile(filepath.Join("..", "..", "..", "..", "tests", "fixtures", "outbound", "contract-v1.json"))
	if err != nil {
		t.Fatal(err)
	}
	var fixture struct {
		Version int `json:"contract_version"`
		Cases   []struct {
			ID     string          `json:"id"`
			Policy json.RawMessage `json:"policy"`
			Valid  bool            `json:"valid"`
		} `json:"policy_cases"`
	}
	if err := json.Unmarshal(data, &fixture); err != nil {
		t.Fatal(err)
	}
	if fixture.Version != 1 || len(fixture.Cases) == 0 {
		t.Fatal("expected outbound contract v1 with policy examples")
	}
	for _, example := range fixture.Cases {
		t.Run(example.ID, func(t *testing.T) {
			cfg := dualConfig()
			cfg.AllowNet = []string{"initial.example.org"}
			tap := startNetworkWith(t, cfg)
			confirmLink(t, tap, cfg.IPv6, http.StatusNoContent)
			readPolicy := func() outboundPolicy {
				t.Helper()
				response := httptest.NewRecorder()
				tap.policy.ServeHTTP(response, httptest.NewRequest(http.MethodGet, "/network/outbound", nil))
				var policy outboundPolicy
				if response.Code != http.StatusOK {
					t.Fatalf("read policy: status=%d body=%s", response.Code, response.Body)
				}
				if err := json.Unmarshal(response.Body.Bytes(), &policy); err != nil {
					t.Fatal(err)
				}
				return policy
			}
			want := readPolicy()
			status := http.StatusBadRequest
			if example.Valid {
				status = http.StatusOK
				want = outboundPolicy{}
				if err := json.Unmarshal(example.Policy, &want); err != nil {
					t.Fatal(err)
				}
				if want.AllowNet == nil {
					want.AllowNet = []string{}
				}
			}
			replacePolicy(t, tap, string(example.Policy), status)
			if got := readPolicy(); !reflect.DeepEqual(got, want) {
				t.Fatalf("policy after replacement: got=%+v want=%+v", got, want)
			}
		})
	}
}

func TestOutboundPolicyUDPReplacementAndDisable(t *testing.T) {
	tap := startNetwork(t, nil)
	for _, step := range []struct {
		body    string
		allowed bool
	}{
		{`{"mode":"enabled","allow_net":["198.51.100.9"]}`, true},
		{`{"mode":"enabled","allow_net":["example.com"]}`, false},
		{`{"mode":"enabled"}`, true},
		{`{"mode":"disabled"}`, false},
		{`{"mode":"enabled"}`, true},
	} {
		replacePolicy(t, tap, step.body, http.StatusOK)
		// A new destination port creates a new UDP flow each time.
		conn, port := listenUDP(t)
		tap.send(t, udpFrame(t, unlistedIP, port, []byte(probePayload)))
		if !step.allowed {
			assertDatagramDropped(t, conn, "updated policy %s", step.body)
			continue
		}
		_ = conn.SetReadDeadline(time.Now().Add(forwardWindow))
		buf := make([]byte, 1024)
		n, _, err := conn.ReadFrom(buf)
		if err != nil || string(buf[:n]) != probePayload {
			t.Fatalf("allowed UDP after %s: payload=%q error=%v", step.body, buf[:n], err)
		}
	}
}

func TestOutboundPolicyTCPReplacement(t *testing.T) {
	cfg := testGvproxyConfig()
	listener, port := listenTCP(t)
	var connects atomic.Int32
	tap := startNetworkWithSeams(t, cfg, networkSeams{
		connect: func(ctx context.Context, _ egressTarget) (net.Conn, error) {
			connects.Add(1)
			return (&net.Dialer{}).DialContext(ctx, "tcp", listener.Addr().String())
		},
	})
	dial := startGuestStack(t, tap, cfg)
	go func() {
		for {
			conn, err := listener.Accept()
			if err != nil {
				return
			}
			go func() { defer conn.Close(); _, _ = io.Copy(conn, conn) }()
		}
	}()
	established, err := dial(unlistedIP, port)
	if err != nil {
		t.Fatal(err)
	}
	defer established.Close()
	echo := func() {
		t.Helper()
		_ = established.SetDeadline(time.Now().Add(forwardWindow))
		if _, err := established.Write([]byte("existing")); err != nil {
			t.Fatal(err)
		}
		response := make([]byte, len("existing"))
		if _, err := io.ReadFull(established, response); err != nil || string(response) != "existing" {
			t.Fatalf("established flow interrupted: response=%q error=%v", response, err)
		}
	}
	echo()
	if got := connects.Load(); got != 1 {
		t.Fatalf("unrestricted startup used selected connector %d times, want 1", got)
	}
	for _, step := range []struct {
		body    string
		allowed bool
	}{
		{`{"mode":"enabled","allow_net":["198.51.100.9"]}`, true},
		{`{"mode":"enabled","allow_net":["example.com"]}`, false},
		{`{"mode":"enabled","allow_net":[]}`, true},
		{fmt.Sprintf(`{"mode":"enabled","allow_net":["198.51.100.0/24"],"deny_net":["198.51.100.9:%d"]}`, port), false},
		{fmt.Sprintf(`{"mode":"enabled","allow_net":["198.51.100.9:%d"],"deny_net":[]}`, port), true},
		{fmt.Sprintf(`{"mode":"enabled","allow_net":["198.51.100.9:%d"]}`, port-1), false},
	} {
		wantConnects := connects.Load()
		if step.allowed {
			wantConnects++
		}
		replacePolicy(t, tap, step.body, http.StatusOK)
		conn, err := dial(unlistedIP, port)
		if err == nil {
			_ = conn.SetDeadline(time.Now().Add(forwardWindow))
			_, err = conn.Write([]byte("probe"))
			if err == nil {
				response := make([]byte, 5)
				_, err = io.ReadFull(conn, response)
				if err == nil && string(response) != "probe" {
					t.Fatal("bad echo")
				}
			}
			_ = conn.Close()
		}
		if (err == nil) != step.allowed {
			t.Fatalf("TCP after %s: %v", step.body, err)
		}
		echo()
		if got := connects.Load(); got != wantConnects {
			t.Fatalf("TCP after %s used selected connector %d times, want %d", step.body, got, wantConnects)
		}
	}
}

func TestOutboundPolicyRejectsInvalidReplacementWithoutChangingCurrent(t *testing.T) {
	tap := startNetwork(t, []string{"example.com"})
	for _, body := range []string{
		`{}`, `{"mode":"off"}`, `{"mode":"disabled","allow_net":["example.com"]}`,
		`{"mode":"enabled","allow_net":[""]}`, `{"mode":"enabled","allow_net":["10.0.0.0/33"]}`,
		`{"mode":"enabled","allow_net":["a.com,b.com"]}`, `{"mode":"enabled","unknown":true}`,
		`{"mode":"enabled"}{}`,
	} {
		replacePolicy(t, tap, body, http.StatusBadRequest)
	}
	response := httptest.NewRecorder()
	tap.policy.ServeHTTP(response, httptest.NewRequest(http.MethodGet, "/network/outbound", nil))
	var policy outboundPolicy
	if err := json.Unmarshal(response.Body.Bytes(), &policy); err != nil {
		t.Fatal(err)
	}
	if policy.Mode != "enabled" || len(policy.AllowNet) != 1 || policy.AllowNet[0] != "example.com" {
		t.Fatalf("invalid request changed policy: %+v", policy)
	}
}

// Create accepts padded rules and the filter trims them, so a replacement
// carrying a saved padded rule must be accepted too.
func TestOutboundPolicyAcceptsPaddedRules(t *testing.T) {
	tap := startNetwork(t, nil)
	replacePolicy(t, tap, `{"mode":"enabled","allow_net":[" example.com ","10.0.0.0/8 "]}`, http.StatusOK)
	replacePolicy(t, tap, `{"mode":"enabled","allow_net":["  "]}`, http.StatusBadRequest)
}

func TestOutboundPolicyInitialEmptyListIsAnArray(t *testing.T) {
	tap := startNetwork(t, nil)
	response := httptest.NewRecorder()
	tap.policy.ServeHTTP(response, httptest.NewRequest(http.MethodGet, "/network/outbound", nil))
	if strings.Contains(response.Body.String(), "null") {
		t.Fatalf("initial policy must be readable by SDK Vec fields: %s", response.Body)
	}
}
