// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"reflect"
	"testing"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
)

func TestRunnerNetworkPolicyCarriesEveryFieldAndNothingForAnAbsentPolicy(t *testing.T) {
	if got := runnerNetworkPolicy(nil); got != (sdk.RunnerNetworkPolicy{}) {
		t.Fatalf("absent policy became %+v", got)
	}
	got := runnerNetworkPolicy(&dto.NetworkRateLimitDTO{
		TxKbps: 20000, RxKbps: 200000, TxBurstBytes: 5242880, RxBurstBytes: 1048576,
		TxPps: 15000, RxPps: 25000, MaxActiveConnections: 1024, MaxNewCps: 100, CpsBurst: 64,
	})
	want := sdk.RunnerNetworkPolicy{
		TxKbps: 20000, RxKbps: 200000, TxBurstBytes: 5242880, RxBurstBytes: 1048576,
		TxPps: 15000, RxPps: 25000, MaxActiveConnections: 1024, MaxNewCps: 100, CpsBurst: 64,
	}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("runner policy = %+v, want %+v", got, want)
	}
}
