package main

import (
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"

	"github.com/containers/gvisor-tap-vsock/pkg/virtualnetwork"
)

// statsHandler is the single shared entrypoint for both the control-plane
// HTTP GET /stats endpoint and in-process FFI stats collection.
//
// It delegates to gvproxy's upstream /stats handler and merges the bridge's
// shaper snapshot under the top-level "Shaper" key using
// map[string]json.RawMessage so upstream >2^53 integers, unknown fields, and
// non-200 HTTP status codes pass through without precision loss or mutation.
func statsHandler(services http.Handler, shaper *shaperStats) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		rec := httptest.NewRecorder()
		services.ServeHTTP(rec, r)

		for k, vals := range rec.Header() {
			w.Header()[k] = append([]string(nil), vals...)
		}

		if rec.Code != http.StatusOK {
			w.WriteHeader(rec.Code)
			_, _ = w.Write(rec.Body.Bytes())
			return
		}

		merged, err := mergeShaperStats(rec.Body.Bytes(), shaper)
		if err != nil {
			http.Error(w, "failed to merge shaper stats: "+err.Error(), http.StatusInternalServerError)
			return
		}
		if w.Header().Get("Content-Type") == "" {
			w.Header().Set("Content-Type", "application/json")
		}
		w.Header().Del("Content-Length")
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write(merged)
	}
}

func mergeShaperStats(upstream []byte, shaper *shaperStats) ([]byte, error) {
	var payload map[string]json.RawMessage
	if err := json.Unmarshal(upstream, &payload); err != nil {
		return nil, err
	}
	if payload == nil {
		return nil, fmt.Errorf("upstream /stats payload is null")
	}

	var snap shaperSnapshot
	if shaper != nil {
		snap = shaper.snapshot()
	}
	rawShaper, err := json.Marshal(snap)
	if err != nil {
		return nil, err
	}
	payload["Shaper"] = rawShaper
	return json.Marshal(payload)
}

// collectNetworkStats extracts statistics from VirtualNetwork via the same
// statsHandler served on the control socket's GET /stats endpoint.
func collectNetworkStats(vn *virtualnetwork.VirtualNetwork, shaper *shaperStats) string {
	if vn == nil {
		return ""
	}
	return collectStatsFromHandler(statsHandler(vn.ServicesMux(), shaper))
}

func collectStatsFromHandler(handler http.Handler) string {
	req := httptest.NewRequest(http.MethodGet, "/stats", nil)
	rec := httptest.NewRecorder()
	handler.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK {
		return ""
	}
	return rec.Body.String()
}
