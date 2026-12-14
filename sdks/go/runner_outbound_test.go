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
	boot := "previous-boot"
	_, err := network.OutboundStatus(t.Context(), &boot)
	if !networkErrorCode(err, ErrUnsupported) || boot != "" {
		t.Fatalf("remote recovery status: boot %q, %v", boot, err)
	}
	for _, outputs := range [][]*string{{nil}, {&boot, &boot}} {
		if _, err := network.OutboundStatus(t.Context(), outputs...); !networkErrorCode(err, ErrInvalidArgument) {
			t.Fatalf("invalid boot outputs: %v", err)
		}
	}
	candidate := OutboundSnapshot{Revision: "rev-b", Policy: OutboundPolicy{Mode: NetworkModeEnabled}}
	if _, err := network.ReplaceOutboundSnapshot(t.Context(), "rev-a", candidate, "boot-a", "boot-b"); !networkErrorCode(err, ErrInvalidArgument) {
		t.Fatalf("multiple boot preconditions: %v", err)
	}
	for _, tc := range []struct {
		boot string
		code ErrorCode
	}{
		{"", ErrInvalidArgument},
		{"invalid boot", ErrInvalidArgument},
		{"boot-a", ErrUnsupported},
	} {
		outcome, err := network.ReplaceOutboundSnapshot(t.Context(), "rev-a", candidate, tc.boot)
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
