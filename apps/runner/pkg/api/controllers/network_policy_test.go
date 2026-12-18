package controllers

import (
	"net/http"
	"net/http/httptest"
	"strconv"
	"strings"
	"testing"

	"github.com/gin-gonic/gin"
)

func TestNetworkPolicyRejectsInvalidBodiesBeforeRunnerLookup(t *testing.T) {
	router := gin.New()
	router.PUT("/boxes/:boxId/network/outbound", BoxliteSetOutboundNetwork)
	for _, body := range []string{
		`{}`, `{"mode":"off"}`, `{"mode":"enabled","unknown":1}`,
		`{"mode":"disabled","allow_net":["example.com"]}`, `{"mode":"enabled"}{}`,
	} {
		w := httptest.NewRecorder()
		r := httptest.NewRequest(http.MethodPut, "/boxes/box1/network/outbound", strings.NewReader(body))
		router.ServeHTTP(w, r)
		if w.Code != http.StatusBadRequest || !strings.Contains(w.Body.String(), `"code":"invalid_argument"`) {
			t.Fatalf("body %s: %d %s", body, w.Code, w.Body)
		}
	}
}

func TestNetworkPolicyAcceptsExactBoxTimestamp(t *testing.T) {
	for _, want := range []uint64{0, 42, 9007199254740991} {
		h := make(http.Header)
		if want != 0 {
			h.Set("X-Boxlite-Box-Updated-At-Ms", strconv.FormatUint(want, 10))
		}
		if got, ok := boxUpdateStamp(h); !ok || got != want {
			t.Errorf("timestamp %d: got %d, valid %v", want, got, ok)
		}
	}
}

func TestNetworkPolicyRejectsAmbiguousBoxTimestamp(t *testing.T) {
	router := gin.New()
	router.PUT("/boxes/:boxId/network/outbound", BoxliteSetOutboundNetwork)
	for _, values := range [][]string{{""}, {"0"}, {"-1"}, {"+1"}, {"01"}, {"1.5"}, {"41", "42"}, {"41,42"}, {"9007199254740992"}} {
		w := httptest.NewRecorder()
		r := httptest.NewRequest(http.MethodPut, "/boxes/box1/network/outbound", strings.NewReader(`{"mode":"enabled"}`))
		for _, value := range values {
			r.Header.Add("X-Boxlite-Box-Updated-At-Ms", value)
		}
		router.ServeHTTP(w, r)
		if w.Code != http.StatusBadRequest || !strings.Contains(w.Body.String(), `"code":"invalid_argument"`) {
			t.Fatalf("timestamp %q: %d %s", values, w.Code, w.Body)
		}
	}
}
