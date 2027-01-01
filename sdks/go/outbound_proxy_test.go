//go:build unix

package boxlite

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
)

const managedCapability = `{"capabilities":{"outbound_proxy_registry_enabled":true}}`

func TestProxyCredentialReplacementAcrossABI(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(http.ResponseWriter, *http.Request) {
		t.Error("registry credentials must not cross plaintext HTTP")
	}))
	defer server.Close()
	runtime, err := NewRest(BoxliteRestOptions{URL: server.URL})
	if err != nil {
		t.Fatal(err)
	}
	defer runtime.Close()
	credential, err := NewProxyCredential("example", "placeholder")
	if err != nil {
		t.Fatal(err)
	}
	const id = "4071a5f8-fa8d-436e-a628-2f69c0ef491a"
	endpoint := "https://proxy.example"
	for _, tc := range []struct {
		id   string
		url  *string
		want string
	}{
		{"", &endpoint, "registration ID"},
		{id, nil, "URL"},
		{"invalid", &endpoint, "registration ID"},
		{id, &endpoint, "HTTPS"},
	} {
		_, err := runtime.UpdateOutboundProxy(context.Background(), "office", ProxyUpdate{
			Credential: credential, RegistrationID: tc.id, URL: tc.url,
		})
		if err == nil || !strings.Contains(err.Error(), tc.want) {
			t.Fatalf("want %q, got %v", tc.want, err)
		}
	}
}

func TestManagedProxyRequiresIdentityAcrossABI(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(http.ResponseWriter, *http.Request) {
		t.Error("registry changes must not cross plaintext HTTP")
	}))
	defer server.Close()
	runtime, err := NewRest(BoxliteRestOptions{URL: server.URL})
	if err != nil {
		t.Fatal(err)
	}
	defer runtime.Close()
	ctx := context.Background()
	endpoint := "https://proxy.example"
	for _, tc := range []struct{ id, want string }{
		{"", "registration ID"},
		{"invalid", "registration ID"},
		{"4071a5f8-fa8d-436e-a628-2f69c0ef491a", "HTTPS"},
	} {
		_, renameErr := runtime.UpdateOutboundProxy(ctx, "office", ProxyUpdate{RegistrationID: tc.id, URL: &endpoint})
		_, clearErr := runtime.UpdateOutboundProxy(ctx, "office", ProxyUpdate{RegistrationID: tc.id, ClearCredential: true})
		_, deleteErr := runtime.DeleteOutboundProxy(ctx, "office", tc.id)
		for operation, err := range map[string]error{"endpoint": renameErr, "clear": clearErr, "delete": deleteErr} {
			if err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Errorf("%s with ID %q: want %q, got %v", operation, tc.id, tc.want, err)
			}
		}
	}
}

func outboundNetwork(t *testing.T, handler http.HandlerFunc) *Network {
	t.Helper()
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method == http.MethodGet && r.URL.Path == "/v1/boxes/box1" {
			_, _ = io.WriteString(w, `{"box_id":"box1","status":"running","created_at":"2026-07-14T00:00:00Z","updated_at":"2026-07-14T00:00:00Z","image":"alpine","cpus":1,"memory_mib":256}`)
			return
		}
		handler(w, r)
	}))
	t.Cleanup(server.Close)
	rt, err := NewRest(BoxliteRestOptions{URL: server.URL})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = rt.Close() })
	box, err := rt.Get(context.Background(), "box1")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = box.Close() })
	network, err := box.Network()
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = network.Close() })
	return network
}

func TestManagedProxyUDPCrossesABI(t *testing.T) {
	var writes atomic.Int32
	network := outboundNetwork(t, func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/v1/config" {
			_, _ = io.WriteString(w, managedCapability)
			return
		}
		var body map[string]json.RawMessage
		if r.Method != "PUT" || json.NewDecoder(r.Body).Decode(&body) != nil ||
			string(body["udp"]) != `"proxy"` || body["proxy"] != nil {
			t.Errorf("unexpected rules request: %v", body)
		}
		writes.Add(1)
		_ = json.NewEncoder(w).Encode(body)
	})
	if err := network.UpdateOutboundWithUDP(context.Background(), OutboundNetworkSpec{}, UDPProxy); err != nil {
		t.Fatal(err)
	}
	if writes.Load() != 1 {
		t.Fatal("expected one rules update")
	}
}

func TestManagedProxyOutcomesCrossABI(t *testing.T) {
	for _, tc := range []struct {
		name       string
		httpStatus int
		body       string
		state      ProxyMutationState
	}{
		{"blocked", 403, `{}`, ProxyRejected},
		{"unconfirmed", 200, `{"mode":"enabled"}`, ProxyUnknown},
		{"accepted", 200, `{"mode":"enabled","allow_net":[],"proxy":null}`, ProxyAccepted},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var writes atomic.Int32
			network := outboundNetwork(t, func(w http.ResponseWriter, r *http.Request) {
				switch r.Method + " " + r.URL.Path {
				case "GET /v1/config":
					_, _ = io.WriteString(w, managedCapability)
				case "PUT /v1/boxes/box1/network/outbound":
					writes.Add(1)
					var body map[string]json.RawMessage
					if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
						t.Error(err)
					}
					if len(body) != 1 || string(body["proxy"]) != "null" || r.Header.Get("If-Match") != "" {
						t.Error("expected only a null binding")
					}
					w.WriteHeader(tc.httpStatus)
					_, _ = io.WriteString(w, tc.body)
				default:
					t.Errorf("unexpected request %s %s", r.Method, r.URL.Path)
					w.WriteHeader(404)
				}
			})
			outcome, err := network.SetManagedProxy(context.Background(), nil)
			if outcome.State != tc.state || int(outcome.HTTPStatus) != tc.httpStatus {
				t.Fatalf("wrong ABI outcome: %+v (%v)", outcome, err)
			}
			if tc.state != ProxyAccepted {
				var mutationError *ProxyMutationError
				if !errors.As(err, &mutationError) || mutationError.Outcome != outcome {
					t.Fatalf("missing typed mutation outcome: %v", err)
				}
			} else if err != nil {
				t.Fatal(err)
			}
			if writes.Load() != 1 {
				t.Fatal("unbind replayed the write")
			}
		})
	}
}

func TestManagedProxyCreateAdmissionCrossABI(t *testing.T) {
	for _, tc := range []struct {
		body      string
		status    int
		admission ManagedCreateAdmission
		id        string
		udp       OutboundUDPMode
	}{
		{`{"message":"invalid input"}`, 400, ManagedCreateRejected, "", ""},
		{`{"boxId":"existing-box"}`, 408, ManagedCreateAdmitted, "existing-box", ""},
		{`{"boxId":"invalid/box"}`, 408, ManagedCreateUnknown, "", ""},
		{`{"boxId":"possible-box"}`, 502, ManagedCreateUnknown, "possible-box", ""},
		{`{"boxId":"existing-box"}`, 408, ManagedCreateAdmitted, "existing-box", UDPProxy},
	} {
		var writes atomic.Int32
		server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			if r.URL.Path == "/v1/config" {
				_, _ = io.WriteString(w, managedCapability)
				return
			}
			if r.Method != http.MethodPost || r.URL.Path != "/v1/boxes" {
				t.Error("unexpected managed create route")
			}
			writes.Add(1)
			var request struct {
				Network struct{ Outbound map[string]json.RawMessage }
			}
			if err := json.NewDecoder(r.Body).Decode(&request); err != nil {
				t.Error(err)
			}
			out := request.Network.Outbound
			if tc.udp == "" {
				if out["proxy"] != nil || out["udp"] != nil {
					t.Error("unbound create should omit proxy and udp")
				}
			} else if string(out["proxy"]) != `"office"` || string(out["udp"]) != `"proxy"` {
				t.Errorf("unexpected create selection: %v", out)
			}
			w.WriteHeader(tc.status)
			_, _ = io.WriteString(w, tc.body)
		}))
		runtime, err := NewRest(BoxliteRestOptions{URL: server.URL})
		if err != nil {
			server.Close()
			t.Fatal(err)
		}
		var box *Box
		if tc.udp == "" {
			box, err = runtime.CreateWithOutboundProxy(context.Background(), "alpine", nil)
		} else {
			box, err = runtime.CreateWithOutboundProxyUDP(context.Background(), "alpine", "office", tc.udp)
		}
		_ = runtime.Close()
		server.Close()
		var outcome *ManagedCreateError
		if box != nil || !errors.As(err, &outcome) || outcome.Admission != tc.admission || outcome.BoxID != tc.id || int(outcome.HTTPStatus) != tc.status {
			t.Fatalf("wrong admission evidence: %+v", err)
		}
		if writes.Load() != 1 {
			t.Fatal("create replayed the write")
		}
	}
}
