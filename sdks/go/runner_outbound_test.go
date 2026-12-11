//go:build unix && boxlite_runner

package boxlite

import (
	"net/http"
	"testing"
)

func TestOutboundRecoveryDoesNotFallBackOnRemoteBackend(t *testing.T) {
	requests := make(chan string, 4)
	network := outboundNetwork(t, func(w http.ResponseWriter, r *http.Request) {
		requests <- r.Method + " " + r.URL.Path
		http.Error(w, "unexpected request", http.StatusInternalServerError)
	})
	status, err := network.RunnerOutboundStatus(t.Context())
	if !networkErrorCode(err, ErrUnsupported) || status.BootID != "" {
		t.Fatalf("remote recovery status: %+v, %v", status, err)
	}
	candidate := OutboundSnapshot{Revision: "rev-b", Policy: OutboundPolicy{Mode: NetworkModeEnabled}}
	for _, tc := range []struct {
		boot string
		code ErrorCode
	}{
		{"", ErrInvalidArgument},
		{"invalid boot", ErrInvalidArgument},
		{"boot-a", ErrUnsupported},
	} {
		outcome, err := network.RunnerReplaceOutboundSnapshot(t.Context(), tc.boot, "rev-a", candidate)
		if !networkErrorCode(err, tc.code) || outcome != "" {
			t.Fatalf("remote recovery with %q: %q, %v", tc.boot, outcome, err)
		}
	}
	select {
	case request := <-requests:
		t.Fatalf("private recovery dispatched to the remote backend: %s", request)
	default:
	}
}
