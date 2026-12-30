//go:build unix

package boxlite

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"reflect"
	"strings"
	"sync/atomic"
	"testing"
)

func TestNetworkPolicyCreateCrossFFI(t *testing.T) {
	for _, tc := range []struct {
		name string
		deny []string
		want string
	}{
		{"omitted", nil, `{"mode":"enabled"}`},
		{"empty", []string{}, `{"outbound":{"mode":"enabled","deny_net":[]},"inbound":{"mode":"disabled"}}`},
		{"populated", []string{"example.com:443"}, `{"outbound":{"mode":"enabled","deny_net":["example.com:443"]},"inbound":{"mode":"disabled"}}`},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var want map[string]any
			if err := json.Unmarshal([]byte(tc.want), &want); err != nil {
				t.Fatal(err)
			}
			var calls atomic.Int32
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				if calls.Add(1) != 1 || r.Method != http.MethodPost || r.RequestURI != "/v1/boxes" ||
					r.Header.Get("Content-Type") != "application/json" {
					t.Errorf("unexpected %s %s content type %q", r.Method, r.RequestURI, r.Header.Get("Content-Type"))
					http.Error(w, "unexpected request", http.StatusBadRequest)
					return
				}
				var body struct {
					Image   string         `json:"image"`
					Network map[string]any `json:"network"`
				}
				if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
					t.Error(err)
				} else if body.Image != "alpine:latest" || !reflect.DeepEqual(body.Network, want) {
					t.Errorf("got image %q network %#v, want alpine:latest and %s", body.Image, body.Network, tc.want)
				}
				w.Header().Set("Content-Type", "application/json")
				_, _ = io.WriteString(w, `{"box_id":"box1","status":"running","created_at":"2026-07-14T00:00:00Z","updated_at":"2026-07-14T00:00:00Z","image":"alpine:latest","cpus":1,"memory_mib":256}`)
			}))
			defer server.Close()
			rt, err := NewRest(BoxliteRestOptions{URL: server.URL})
			if err != nil {
				t.Fatal(err)
			}
			defer rt.Close()
			box, err := rt.Create(context.Background(), "alpine:latest", WithNetwork(NetworkSpec{
				Outbound: OutboundNetworkSpec{Mode: NetworkModeEnabled, DenyNet: tc.deny},
			}))
			if err != nil {
				t.Fatal(err)
			}
			defer box.Close()
			if calls.Load() != 1 {
				t.Fatalf("got %d requests, want one creation", calls.Load())
			}
		})
	}
}

func TestNetworkPolicyCreateRejectsLossyRules(t *testing.T) {
	var calls atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		calls.Add(1)
		http.Error(w, "unexpected create", http.StatusBadRequest)
	}))
	defer server.Close()
	rt, err := NewRest(BoxliteRestOptions{URL: server.URL})
	if err != nil {
		t.Fatal(err)
	}
	defer rt.Close()
	for _, rule := range []string{"api.example.org\x00:443", "\xff"} {
		for field, outbound := range map[string]OutboundNetworkSpec{
			"allow_net": {Mode: NetworkModeEnabled, AllowNet: []string{rule}},
			"deny_net":  {Mode: NetworkModeEnabled, DenyNet: []string{rule}},
		} {
			_, err := rt.Create(context.Background(), "alpine:latest", WithNetwork(NetworkSpec{Outbound: outbound}))
			if err == nil || !strings.Contains(err.Error(), field) {
				t.Errorf("expected %s error for %q, got %v", field, rule, err)
			}
		}
	}
	if n := calls.Load(); n != 0 {
		t.Errorf("invalid rules sent %d requests", n)
	}
}

func TestNetworkPolicyUpdatesCrossFFI(t *testing.T) {
	type request struct {
		path   string
		mode   NetworkMode
		rules  []string
		denies json.RawMessage
	}
	requests := make(chan request, 5)
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method == http.MethodGet && r.URL.Path == "/v1/boxes/box1" {
			_, _ = io.WriteString(w, `{"box_id":"box1","status":"running","created_at":"2026-07-14T00:00:00Z","updated_at":"2026-07-14T00:00:00Z","image":"alpine","cpus":1,"memory_mib":256}`)
			return
		}
		if r.Method != http.MethodPut {
			http.NotFound(w, r)
			return
		}
		if r.URL.RawQuery != "" || r.Header.Get("Content-Type") != "application/json" {
			t.Errorf("unexpected PUT %s content type %q", r.URL, r.Header.Get("Content-Type"))
		}
		var policy struct {
			Mode     NetworkMode     `json:"mode"`
			AllowNet []string        `json:"allow_net"`
			DenyNet  json.RawMessage `json:"deny_net"`
		}
		if err := json.NewDecoder(r.Body).Decode(&policy); err != nil {
			t.Error(err)
			return
		}
		requests <- request{r.URL.Path, policy.Mode, policy.AllowNet, policy.DenyNet}
		w.Header().Set("Content-Type", "application/json")
		if policy.Mode == NetworkModeDisabled {
			w.WriteHeader(400)
			_, _ = io.WriteString(w, `{"error":{"message":"unsupported","type":"UnsupportedError","code":"unsupported"}}`)
			return
		}
		_, _ = io.WriteString(w, `{}`)
	}))
	defer server.Close()
	rt, err := NewRest(BoxliteRestOptions{URL: server.URL})
	if err != nil {
		t.Fatal(err)
	}
	defer rt.Close()
	box, err := rt.Get(context.Background(), "box1")
	if err != nil {
		t.Fatal(err)
	}
	defer box.Close()
	network, err := box.Network()
	if err != nil {
		t.Fatal(err)
	}
	defer network.Close()
	if err := network.UpdateInbound(context.Background(), InboundNetworkSpec{Mode: NetworkModeEnabled}); err != nil {
		t.Fatal(err)
	}
	if err := network.UpdateOutbound(context.Background(), OutboundNetworkSpec{Mode: NetworkModeEnabled}); err != nil {
		t.Fatal(err)
	}
	if err := network.UpdateOutbound(context.Background(), OutboundNetworkSpec{Mode: NetworkModeDisabled}); !networkErrorCode(err, ErrUnsupported) {
		t.Fatalf("want unsupported, got %v", err)
	}
	first, second := <-requests, <-requests
	if first.path != "/v1/boxes/box1/network/inbound" || second.path != "/v1/boxes/box1/network/outbound" || second.rules == nil || second.denies != nil {
		t.Fatalf("wrong wire requests: %+v %+v", first, second)
	}
	<-requests // disabled request
	for _, denies := range [][]string{{"example.com:443"}, {}} {
		if err := network.UpdateOutbound(context.Background(), OutboundNetworkSpec{
			Mode: NetworkModeEnabled, DenyNet: denies,
		}); err != nil {
			t.Fatal(err)
		}
		expected, _ := json.Marshal(denies)
		if got := <-requests; got.path != second.path || string(got.denies) != string(expected) {
			t.Fatalf("deny_net = %s, want %s", got.denies, expected)
		}
	}
	if err := network.UpdateOutbound(context.Background(), OutboundNetworkSpec{Mode: NetworkModeDisabled, AllowNet: []string{"example.com"}}); !networkErrorCode(err, ErrInvalidArgument) {
		t.Fatalf("want invalid argument, got %v", err)
	}
}

func networkErrorCode(err error, code ErrorCode) bool {
	var sdkError *Error
	return errors.As(err, &sdkError) && sdkError.Code == code
}
