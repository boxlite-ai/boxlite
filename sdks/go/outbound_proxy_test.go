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
	"sync"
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

func TestClosedRuntimeRejectsCreationBeforeFFI(t *testing.T) {
	r, err := NewRest(BoxliteRestOptions{URL: "http://127.0.0.1:1"})
	if err != nil {
		t.Fatal(err)
	}
	if err := r.Close(); err != nil {
		t.Fatal(err)
	}
	if _, err := r.Create(context.Background(), "alpine"); !errors.Is(err, ErrRuntimeClosed) {
		t.Errorf("closed Create passed its handle to C: %v", err)
	}
	if _, _, err := r.GetOrCreate(context.Background(), "alpine", WithName("fresh")); !errors.Is(err, ErrRuntimeClosed) {
		t.Errorf("closed GetOrCreate passed its handle to C: %v", err)
	}
}

func TestOrphanCleanupCannotTargetAnAlias(t *testing.T) {
	var gone atomic.Bool
	var mutations atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, req *http.Request) {
		if req.Method != http.MethodGet {
			mutations.Add(1)
			w.WriteHeader(http.StatusNoContent)
			return
		}
		id := "box1"
		if gone.Load() {
			id = "box2"
		}
		_, _ = io.WriteString(w, `{"box_id":"`+id+`","name":"box1","status":"running","created_at":"2026-07-14T00:00:00Z","updated_at":"2026-07-14T00:00:00Z","image":"alpine","cpus":1,"memory_mib":256}`)
	}))
	defer server.Close()
	r, err := NewRest(BoxliteRestOptions{URL: server.URL})
	if err != nil {
		t.Fatal(err)
	}
	defer r.Close()
	box, err := r.Get(context.Background(), "box1")
	if err != nil || box == nil {
		t.Fatalf("get original: %v", err)
	}
	gone.Store(true)
	handle := box.handle
	box.handle = nil
	r.forceRemoveOrphanBox(handle)
	if n := mutations.Load(); n != 0 {
		t.Fatalf("cleanup sent %d mutations to another Box named box1", n)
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

func TestManagedProxyRejectsMalformedPoliciesBeforeDispatch(t *testing.T) {
	var calls atomic.Int32
	network := outboundNetwork(t, func(w http.ResponseWriter, r *http.Request) {
		calls.Add(1)
		if r.Method == http.MethodGet {
			_, _ = io.WriteString(w, managedCapability)
			return
		}
		_, _ = io.Copy(w, r.Body)
	})
	for _, input := range []string{
		`["enabled",[],[],"proxy"]`,
		`[null]`,
		`{"mode":{"enabled":null}}`,
		`{"mode":"enabled","udp":{"proxy":null}}`,
		`{"mode":"enabled","udp":null}`,
		`{"mode":"enabled","proxy":"office"}`,
	} {
		err := network.sendPolicy(context.Background(), []byte(input), false)
		if !IsInvalidArgument(err) {
			t.Errorf("expected InvalidArgument for %s, got %v", input, err)
		}
	}
	if calls.Load() != 0 {
		t.Fatalf("malformed policy reached the server %d times", calls.Load())
	}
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
		{"conflict", 409, `{}`, ProxyUnknown},
		{"accepted-created", 201, `{"mode":"enabled","proxy":null}`, ProxyAccepted},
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
			err := network.SetManagedProxy(context.Background(), nil)
			if tc.state != ProxyAccepted {
				var mutationError *ProxyMutationError
				if !errors.As(err, &mutationError) || mutationError.Outcome.State != tc.state || int(mutationError.Outcome.HTTPStatus) != tc.httpStatus {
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
			box, err = runtime.Create(context.Background(), "alpine", WithOutboundProxy(nil))
		} else {
			name := "office"
			box, err = runtime.Create(context.Background(), "alpine", WithOutboundProxy(&name, tc.udp))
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

func TestProxyOptionsRejectInvalidOrAdoptedCreation(t *testing.T) {
	r, err := NewRest(BoxliteRestOptions{URL: "http://127.0.0.1:1"})
	if err != nil {
		t.Fatal(err)
	}
	defer r.Close()
	ctx := context.Background()
	name, bad := "office", "office\x00suffix"
	for _, opt := range []BoxOption{WithOutboundProxy(nil), WithOutboundProxy(&name)} {
		if _, _, err := r.GetOrCreate(ctx, "alpine", WithName("unused"), opt); err == nil {
			t.Fatal("adoption must reject managed options")
		}
		for _, opts := range [][]BoxOption{{WithCheckpoint("saved"), opt}, {opt, WithCheckpoint("saved")}} {
			if err := buildAndFreeCOptions("", optionsForProxyTest(opts...)); err == nil {
				t.Fatal("checkpoint override accepted")
			}
		}
	}
	for _, opt := range []BoxOption{WithOutboundProxy(&bad), WithOutboundProxy(&name, "blocked\x00proxy"), WithOutboundProxy(nil, UDPBlocked)} {
		_, err := r.Create(ctx, "alpine", opt)
		var failure *ManagedCreateError
		if !errors.As(err, &failure) || failure.Admission != ManagedCreateRejected {
			t.Fatalf("expected local rejection: %v", err)
		}
	}
}

func optionsForProxyTest(opts ...BoxOption) *boxConfig {
	cfg := &boxConfig{}
	for _, opt := range opts {
		opt(cfg)
	}
	return cfg
}

func TestProxyDetailsRejectsNULBeforeLookup(t *testing.T) {
	var requests atomic.Int32
	peer := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, req *http.Request) {
		requests.Add(1)
		http.NotFound(w, req)
	}))
	defer peer.Close()
	r, err := NewRest(BoxliteRestOptions{URL: peer.URL})
	if err != nil {
		t.Fatal(err)
	}
	defer r.Close()
	for _, verify := range []bool{false, true} {
		if _, err := r.GetDetails(context.Background(), "office\x00other", verify); !IsInvalidArgument(err) {
			t.Errorf("verify=%v: expected invalid argument, got %v", verify, err)
		}
	}
	if requests.Load() != 0 {
		t.Errorf("invalid lookup made %d requests", requests.Load())
	}
}

func TestProxyShutdownRejectsVerifiedReadsAndUpdates(t *testing.T) {
	var reads atomic.Int32
	peer := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, req *http.Request) {
		reads.Add(1)
		if req.Method != "GET" || req.URL.Path != "/v1/boxes/box1" {
			t.Errorf("unexpected request after shutdown: %s %s", req.Method, req.URL.Path)
		}
		_, _ = io.WriteString(w, `{"box_id":"box1","status":"running","created_at":"","updated_at":"","image":"alpine","cpus":1,"memory_mib":512,"network":{"outbound":{"mode":"enabled","proxy":"office","udp":"blocked"},"inbound":{"mode":"disabled"}}}`)
	}))
	defer peer.Close()
	r, err := NewRest(BoxliteRestOptions{URL: peer.URL})
	if err != nil {
		t.Fatal(err)
	}
	defer r.Close()
	ctx := context.Background()
	box, err := r.Get(ctx, "box1")
	if err != nil || box == nil {
		t.Fatalf("get Box: %v", err)
	}
	defer box.Close()
	network, err := box.Network()
	if err != nil {
		t.Fatal(err)
	}
	defer network.Close()
	if err := r.Shutdown(ctx, 0); err != nil {
		t.Fatal(err)
	}
	before := reads.Load()
	_, boxErr := box.Details(ctx, true)
	_, runtimeErr := r.GetDetails(ctx, "box1", true)
	name := "office"
	for _, err := range []error{boxErr, runtimeErr, network.SetManagedProxy(ctx, &name), network.SetManagedProxy(ctx, nil)} {
		if !IsStopped(err) {
			t.Errorf("expected Stopped, got %v", err)
		}
	}
	if reads.Load() != before {
		t.Fatal("verified reads or binding changes dispatched after shutdown")
	}
	details, err := box.Details(ctx, false)
	if err != nil || details.Info == nil || details.Binding != nil {
		t.Fatalf("ordinary info should omit binding after shutdown: %+v %v", details, err)
	}
}

func TestProxyDetailsAcrossABI(t *testing.T) {
	var requests []string
	var mu sync.Mutex
	peer := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, req *http.Request) {
		mu.Lock()
		defer mu.Unlock()
		requests = append(requests, req.URL.Path)
		if req.URL.Path == "/v1/config" {
			_, _ = io.WriteString(w, managedCapability)
			return
		}
		proxy := ""
		if req.URL.Path == "/v1/boxes/alias" {
			proxy = `,"proxy":"office","udp":"blocked"`
		}
		_, _ = io.WriteString(w, `{"box_id":"policy-box","name":"alias","status":"running","created_at":"","updated_at":"","image":"alpine","cpus":1,"memory_mib":512,"network":{"outbound":{"mode":"enabled"`+proxy+`},"inbound":{"mode":"disabled"}}}`)
	}))
	defer peer.Close()
	r, err := NewRest(BoxliteRestOptions{URL: peer.URL})
	if err != nil {
		t.Fatal(err)
	}
	defer r.Close()
	ctx := context.Background()
	named, err := r.GetDetails(ctx, "alias", false)
	if err != nil || named.Binding == nil || named.Binding.Proxy == nil || *named.Binding.Proxy != "office" || named.Binding.UDP == nil || *named.Binding.UDP != UDPBlocked {
		t.Fatalf("missing copied binding: %+v %v", named, err)
	}
	ordinary, err := r.GetDetails(ctx, "policy-box", false)
	if err != nil || ordinary.Binding != nil {
		t.Fatalf("unverified metadata: %+v %v", ordinary, err)
	}
	verified, err := r.GetDetails(ctx, "policy-box", true)
	if err != nil || verified.Binding == nil || verified.Binding.Proxy != nil {
		t.Fatalf("unbound: %+v %v", verified, err)
	}
	peer.Close()
	mu.Lock()
	defer mu.Unlock()
	if got := strings.Join(requests, ","); got != "/v1/boxes/alias,/v1/boxes/policy-box,/v1/config,/v1/boxes/policy-box" {
		t.Fatal(got)
	}
}
