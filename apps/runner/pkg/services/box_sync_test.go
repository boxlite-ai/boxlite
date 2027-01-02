// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package services

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"slices"
	"strings"
	"testing"
	"testing/synctest"
	"time"

	apiclient "github.com/boxlite-ai/boxlite/libs/api-client-go"
	sdkboxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/cmd/runner/config"
	blclient "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/boxlite-ai/runner/pkg/models/enums"
)

func TestSyncStateConversions(t *testing.T) {
	s := &BoxSyncService{}
	for _, tc := range []struct {
		local  enums.BoxState
		remote apiclient.BoxState
	}{
		{enums.BoxStateCreating, apiclient.BOXSTATE_CREATING},
		{enums.BoxStateRestoring, apiclient.BOXSTATE_RESTORING},
		{enums.BoxStateDestroyed, apiclient.BOXSTATE_DESTROYED},
		{enums.BoxStateDestroying, apiclient.BOXSTATE_DESTROYING},
		{enums.BoxStateStarted, apiclient.BOXSTATE_STARTED},
		{enums.BoxStateStopped, apiclient.BOXSTATE_STOPPED},
		{enums.BoxStateStarting, apiclient.BOXSTATE_STARTING},
		{enums.BoxStateStopping, apiclient.BOXSTATE_STOPPING},
		{enums.BoxStateError, apiclient.BOXSTATE_ERROR},
		{enums.BoxStateUnknown, apiclient.BOXSTATE_UNKNOWN},
	} {
		if got := s.convertToApiState(tc.local); got != tc.remote {
			t.Errorf("local %v maps to %v, want %v", tc.local, got, tc.remote)
		}
		if got := s.convertFromApiState(tc.remote); got != tc.local {
			t.Errorf("remote %v maps to %v, want %v", tc.remote, got, tc.local)
		}
	}
	if !s.canReport(localContainerState{state: enums.BoxStateError}, apiclient.BOXSTATE_STOPPING) {
		t.Fatal("local failure should be reportable while stopping")
	}
}

// boxStartedAt only converts BoxInfo's zero-value convention. The sync decision
// interprets the result together with State from the same BoxInfo snapshot.
func TestBoxStartedAt(t *testing.T) {
	startedAt := time.UnixMilli(1_769_000_000_123)

	tests := []struct {
		name string
		info sdkboxlite.BoxInfo
		want *time.Time
	}{
		{
			name: "box reports a recorded Running transition",
			info: sdkboxlite.BoxInfo{ID: "box-1", PID: 4242, StartedAt: startedAt},
			want: &startedAt,
		},
		{
			name: "box has no recorded Running transition",
			info: sdkboxlite.BoxInfo{ID: "box-1", PID: 4242},
			want: nil,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got := boxStartedAt(tt.info)

			switch {
			case tt.want == nil && got != nil:
				t.Fatalf("boxStartedAt() = %s, want nil", got)
			case tt.want != nil && got == nil:
				t.Fatalf("boxStartedAt() = nil, want %s", tt.want)
			case tt.want != nil && !got.Equal(*tt.want):
				t.Fatalf("boxStartedAt() = %s, want %s", got, tt.want)
			}
		})
	}
}

// stubBoxReader serves a fixed set of boxes to the sync loop.
func TestSSHUsageReceivesOnlySuccessfulBoxSyncInventory(t *testing.T) {
	r := &stubBoxReader{infos: []sdkboxlite.BoxInfo{{ID: "native", Name: "CloudBox1234", PID: 42}}}
	var snapshots [][]sdkboxlite.BoxInfo
	service := &BoxSyncService{boxlite: r, observeInventory: func(boxes []sdkboxlite.BoxInfo) {
		snapshots = append(snapshots, boxes)
	}}
	if _, err := service.GetLocalContainerStates(t.Context()); err != nil {
		t.Fatal(err)
	}
	r.listErr = context.Canceled
	if _, err := service.GetLocalContainerStates(t.Context()); err == nil {
		t.Fatal("expected inventory error")
	}
	if len(snapshots) != 1 || len(snapshots[0]) != 1 || snapshots[0][0].ID != "native" || snapshots[0][0].Name != "CloudBox1234" {
		t.Fatalf("subscription inventories: %#v", snapshots)
	}
}

type stubBoxReader struct {
	lists   int
	listErr error
	infos   []sdkboxlite.BoxInfo
	pending map[string]blclient.PulledImage
	cleared []string
}

func (r *stubBoxReader) ListInfo(context.Context) ([]sdkboxlite.BoxInfo, error) {
	r.lists++
	return r.infos, r.listErr
}

func (r *stubBoxReader) PendingImageReport(boxId string) (blclient.PulledImage, bool) {
	pulled, ok := r.pending[boxId]
	return pulled, ok
}

func (r *stubBoxReader) ClearPendingImageReport(boxId string) {
	r.cleared = append(r.cleared, boxId)
	delete(r.pending, boxId)
}

// remoteBox builds the wire shape the generated client requires for a Box —
// it rejects a payload missing any required property, so the optional fields
// this test cares about have to travel with the mandatory scaffolding.
func remoteBox(id string, state apiclient.BoxState) map[string]any {
	return map[string]any{
		"id":              id,
		"organizationId":  "org-1",
		"name":            id,
		"user":            "boxlite",
		"env":             map[string]string{},
		"labels":          map[string]string{},
		"public":          false,
		"networkBlockAll": false,
		"target":          "eu",
		"cpu":             1,
		"gpu":             0,
		"memory":          1,
		"disk":            1,
		"state":           string(state),
	}
}

// runnerAPIStub records the state updates the sync loop pushes and can be told
// to reject the transitional-state query the way an older API does.
type runnerAPIStub struct {
	transitionalBoxes           []map[string]any
	rejectTransitional          bool
	startedBoxes                []map[string]any
	stoppedBoxes                []map[string]any
	stoppedRequests             int
	stoppedSkipReconciling      []string
	updates                     map[string]string
	updateBodies                map[string]map[string]any
	transitionalRequests        int
	transitionalStates          []string
	transitionalSkipReconciling []string
}

func (s *runnerAPIStub) handler(t *testing.T) http.Handler {
	t.Helper()
	return http.HandlerFunc(func(response http.ResponseWriter, request *http.Request) {
		response.Header().Set("Content-Type", "application/json")

		if request.Method == http.MethodGet && request.URL.Path == "/box/for-runner" {
			switch request.URL.Query().Get("states") {
			case string(apiclient.BOXSTATE_STARTED):
				_ = json.NewEncoder(response).Encode(s.startedBoxes)
				return
			case string(apiclient.BOXSTATE_STOPPED):
				s.stoppedRequests++
				s.stoppedSkipReconciling = append(s.stoppedSkipReconciling, request.URL.Query().Get("skipReconcilingBoxes"))
				_ = json.NewEncoder(response).Encode(s.stoppedBoxes)
				return
			}
			s.transitionalRequests++
			s.transitionalStates = append(s.transitionalStates, request.URL.Query().Get("states"))
			s.transitionalSkipReconciling = append(s.transitionalSkipReconciling, request.URL.Query().Get("skipReconcilingBoxes"))
			if s.rejectTransitional {
				response.WriteHeader(http.StatusBadRequest)
				_, _ = response.Write([]byte(`{"message":"State creating does not have a corresponding desired state"}`))
				return
			}
			_ = json.NewEncoder(response).Encode(s.transitionalBoxes)
			return
		}

		if request.Method == http.MethodPut {
			if request.URL.RawQuery != "" || !strings.HasPrefix(request.Header.Get("Content-Type"), "application/json") {
				t.Errorf("unexpected state request: %s %q", request.URL, request.Header.Get("Content-Type"))
			}
			var raw map[string]any
			if err := json.NewDecoder(request.Body).Decode(&raw); err != nil {
				t.Errorf("decode state update: %v", err)
			}
			if s.updates == nil {
				s.updates = map[string]string{}
				s.updateBodies = map[string]map[string]any{}
			}
			// /box/{boxId}/state
			state, _ := raw["state"].(string)
			s.updates[request.URL.Path] = state
			s.updateBodies[request.URL.Path] = raw
			response.WriteHeader(http.StatusOK)
			return
		}

		t.Errorf("unexpected request %s %s", request.Method, request.URL.Path)
		response.WriteHeader(http.StatusNotFound)
	})
}

func newSyncServiceForTest(
	server *httptest.Server,
	reader boxStateReader,
) *BoxSyncService {
	config := apiclient.NewConfiguration()
	config.Servers = apiclient.ServerConfigurations{{URL: server.URL}}
	config.HTTPClient = server.Client()

	return &BoxSyncService{
		log:     slog.Default(),
		boxlite: reader,
		client:  apiclient.NewAPIClient(config),
	}
}

func TestSyncLoopRetriesInventoryFailuresUntilCanceled(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		ctx, cancel := context.WithCancel(t.Context())
		defer cancel()
		reader := &stubBoxReader{listErr: errors.New("inventory unavailable")}
		s := NewBoxSyncService(BoxSyncServiceConfig{Logger: slog.Default(), Interval: time.Minute})
		s.boxlite = reader
		s.StartSyncProcess(ctx)
		synctest.Wait()
		if reader.lists != 1 {
			t.Fatalf("initial inventory reads = %d", reader.lists)
		}
		time.Sleep(time.Minute)
		synctest.Wait()
		cancel()
		synctest.Wait()
		time.Sleep(time.Minute)
		if reader.lists != 2 {
			t.Fatalf("inventory reads after one tick and shutdown = %d, want 2", reader.lists)
		}
	})
}

func TestSyncInitializesAndReusesConfiguredAPIClient(t *testing.T) {
	api := &runnerAPIStub{startedBoxes: []map[string]any{remoteBox("box", apiclient.BOXSTATE_STARTED)}}
	server := httptest.NewServer(api.handler(t))
	defer server.Close()
	t.Setenv("BOXLITE_API_URL", server.URL)
	t.Setenv("BOXLITE_RUNNER_TOKEN", "test-token")
	t.Setenv("RUNNER_DOMAIN", "runner.test")
	// GetConfig caches the first URL across repeated test runs.
	cfg, err := config.GetConfig()
	if err != nil {
		t.Fatal(err)
	}
	previous := cfg.BoxliteApiUrl
	cfg.BoxliteApiUrl = server.URL
	t.Cleanup(func() { cfg.BoxliteApiUrl = previous })
	s := NewBoxSyncService(BoxSyncServiceConfig{Logger: slog.Default()})
	states, err := s.GetRemoteBoxStates(t.Context())
	if err != nil || states["box"] != apiclient.BOXSTATE_STARTED || s.client == nil {
		t.Fatalf("initial read: states=%v err=%v", states, err)
	}
	client := s.client
	if _, err := s.GetRemoteBoxStates(t.Context()); err != nil || client != s.client {
		t.Fatalf("client not reused: %v", err)
	}
}

func TestPerformSyncReturnsInventoryErrors(t *testing.T) {
	reader := &stubBoxReader{listErr: errors.New("inventory unavailable")}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusServiceUnavailable)
	}))
	defer server.Close()
	s := newSyncServiceForTest(server, reader)
	if err := s.PerformSync(t.Context()); !errors.Is(err, reader.listErr) {
		t.Fatalf("local inventory failure = %v", err)
	}
	reader.listErr = nil
	if err := s.PerformSync(t.Context()); err == nil || !strings.Contains(err.Error(), "failed to get remote box states") {
		t.Fatalf("remote inventory failure = %v", err)
	}
}

func TestPerformSyncRetriesOnlyUnacknowledgedImageReports(t *testing.T) {
	api := &runnerAPIStub{startedBoxes: []map[string]any{
		remoteBox("retry", apiclient.BOXSTATE_STARTED), remoteBox("accepted", apiclient.BOXSTATE_STARTED),
	}}
	reader := &stubBoxReader{pending: make(map[string]blclient.PulledImage)}
	for _, id := range []string{"retry", "accepted", "local-only"} {
		reader.infos = append(reader.infos, sdkboxlite.BoxInfo{ID: id, State: sdkboxlite.StateRunning})
		reader.pending[id] = blclient.PulledImage{Digest: id, SizeBytes: 123}
	}
	handler := api.handler(t)
	puts := make(map[string]int)
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method == http.MethodPut {
			puts[r.URL.Path]++
			if r.URL.Path == "/box/retry/state" && puts[r.URL.Path] == 1 {
				w.WriteHeader(http.StatusServiceUnavailable)
				return
			}
		}
		handler.ServeHTTP(w, r)
	}))
	defer server.Close()
	s := newSyncServiceForTest(server, reader)
	if err := s.PerformSync(t.Context()); err != nil || !slices.Equal(reader.cleared, []string{"accepted"}) {
		t.Fatalf("first sync: cleared=%v err=%v", reader.cleared, err)
	}
	if err := s.PerformSync(t.Context()); err != nil || !slices.Equal(reader.cleared, []string{"accepted", "retry"}) {
		t.Fatalf("second sync: cleared=%v err=%v", reader.cleared, err)
	}
	if len(puts) != 2 || puts["/box/retry/state"] != 2 || puts["/box/accepted/state"] != 1 {
		t.Fatalf("unexpected state updates: %v", puts)
	}
	if got := api.updateBodies["/box/retry/state"]["imageDigest"]; got != "retry" {
		t.Fatalf("retried image digest = %v", got)
	}
}

func TestPerformSyncConfirmsTransitionalBoxOnlyWithARecordedStart(t *testing.T) {
	tests := []struct {
		name          string
		startedAt     time.Time
		wantStateSent bool
	}{
		{name: "box start recorded", startedAt: time.Now(), wantStateSent: true},
		{name: "Running without a recorded start", wantStateSent: false},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			api := &runnerAPIStub{
				startedBoxes: []map[string]any{},
				transitionalBoxes: []map[string]any{
					remoteBox("box-1", apiclient.BOXSTATE_CREATING),
				},
			}
			server := httptest.NewServer(api.handler(t))
			defer server.Close()

			reader := &stubBoxReader{
				infos: []sdkboxlite.BoxInfo{{
					ID:        "box-1",
					State:     sdkboxlite.StateRunning,
					PID:       77,
					StartedAt: tt.startedAt,
				}},
			}

			service := newSyncServiceForTest(server, reader)
			if err := service.PerformSync(context.Background()); err != nil {
				t.Fatalf("PerformSync: %v", err)
			}

			sentState, sent := api.updates["/box/box-1/state"]
			if sent != tt.wantStateSent {
				t.Fatalf("state update sent = %v (%q), want %v", sent, sentState, tt.wantStateSent)
			}
			if tt.wantStateSent && sentState != string(apiclient.BOXSTATE_STARTED) {
				t.Fatalf("reported state = %q, want %q", sentState, apiclient.BOXSTATE_STARTED)
			}
		})
	}
}

// An API that predates the transitional-state query rejects it. The
// long-standing STARTED reconciliation must survive that on its own.
// The report of what a box's image resolved to cannot ride on a state
// mismatch: the control plane also learns a box is up by polling this runner,
// and whichever observation lands first leaves the other with nothing to say.
// So a box that owes one is pushed even when both sides already agree, and the
// report is dropped only once it has been delivered.
func TestPerformSyncReportsAResolvedImageEvenWhenStatesAgree(t *testing.T) {
	api := &runnerAPIStub{
		startedBoxes:      []map[string]any{remoteBox("box-1", apiclient.BOXSTATE_STARTED)},
		transitionalBoxes: []map[string]any{},
	}
	server := httptest.NewServer(api.handler(t))
	defer server.Close()

	reader := &stubBoxReader{
		infos: []sdkboxlite.BoxInfo{{
			ID:        "box-1",
			State:     sdkboxlite.StateRunning,
			PID:       77,
			StartedAt: time.Now(),
		}},
		pending: map[string]blclient.PulledImage{
			"box-1": {Digest: "sha256:abc", SizeBytes: 987654321},
		},
	}

	service := newSyncServiceForTest(server, reader)
	if err := service.PerformSync(context.Background()); err != nil {
		t.Fatalf("PerformSync: %v", err)
	}

	body, sent := api.updateBodies["/box/box-1/state"]
	if !sent {
		t.Fatal("a box owing an image report must be pushed even with matching states")
	}
	if body["imageDigest"] != "sha256:abc" {
		t.Errorf("imageDigest = %v, want sha256:abc", body["imageDigest"])
	}
	// A real image size, and deliberately one no 32-bit float can hold: a byte
	// count travels as int64 end to end, so anything that narrows it — the
	// field's own type or a cast at the call site — changes the number. 4 KiB
	// would have survived both and proved nothing.
	if body["imageSizeBytes"] != float64(987654321) {
		t.Errorf("imageSizeBytes = %v, want 987654321", body["imageSizeBytes"])
	}
	if len(reader.cleared) != 1 || reader.cleared[0] != "box-1" {
		t.Errorf("a delivered report must be cleared, got %v", reader.cleared)
	}
}

// A push that did not carry the report must not consume it. A box that reaches
// STOPPED before anyone reported its image would otherwise lose the report to a
// state update that never contained it.
func TestPerformSyncKeepsAnUncarriedImageReport(t *testing.T) {
	api := &runnerAPIStub{
		startedBoxes:      []map[string]any{remoteBox("box-1", apiclient.BOXSTATE_STARTED)},
		transitionalBoxes: []map[string]any{},
	}
	server := httptest.NewServer(api.handler(t))
	defer server.Close()

	reader := &stubBoxReader{
		infos: []sdkboxlite.BoxInfo{{ID: "box-1", State: sdkboxlite.StateStopped}},
		pending: map[string]blclient.PulledImage{
			"box-1": {Digest: "sha256:abc", SizeBytes: 987654321},
		},
	}

	service := newSyncServiceForTest(server, reader)
	if err := service.PerformSync(context.Background()); err != nil {
		t.Fatalf("PerformSync: %v", err)
	}

	body := api.updateBodies["/box/box-1/state"]
	if _, carried := body["imageDigest"]; carried {
		t.Error("a stopped box must not report an image it never started")
	}
	if len(reader.cleared) != 0 {
		t.Errorf("a report that was not sent must survive, got cleared %v", reader.cleared)
	}
}

// A box nobody is waiting on a report for keeps the old behaviour: nothing is
// pushed while the two sides agree.
func TestPerformSyncStaysQuietWhenStatesAgreeAndNothingIsOwed(t *testing.T) {
	api := &runnerAPIStub{
		startedBoxes:      []map[string]any{remoteBox("box-1", apiclient.BOXSTATE_STARTED)},
		transitionalBoxes: []map[string]any{},
	}
	server := httptest.NewServer(api.handler(t))
	defer server.Close()

	reader := &stubBoxReader{
		infos: []sdkboxlite.BoxInfo{{
			ID:        "box-1",
			State:     sdkboxlite.StateRunning,
			PID:       77,
			StartedAt: time.Now(),
		}},
	}

	service := newSyncServiceForTest(server, reader)
	if err := service.PerformSync(context.Background()); err != nil {
		t.Fatalf("PerformSync: %v", err)
	}

	if _, sent := api.updates["/box/box-1/state"]; sent {
		t.Error("matching states with nothing owed must not push a state update")
	}
	if reader.lists != 1 {
		t.Fatalf("inventory reads without drift = %d, want 1", reader.lists)
	}
}

// A configured-but-never-booted local record folds into Creating. When that
// snapshot is stale — the box has since booted and the control plane already
// says STARTED — reporting it would walk the box back to CREATING, leave
// desiredState at STARTED, and the pending invariant would then block destroy.
// A box that is up now was never creating; a real runtime exit (STOPPED,
// ERROR) must still be reported, so only Creating is held back.
func TestPerformSyncDoesNotRegressStartedBoxToCreating(t *testing.T) {
	api := &runnerAPIStub{
		startedBoxes:      []map[string]any{remoteBox("box-1", apiclient.BOXSTATE_STARTED)},
		transitionalBoxes: []map[string]any{},
	}
	server := httptest.NewServer(api.handler(t))
	defer server.Close()

	reader := &stubBoxReader{
		infos: []sdkboxlite.BoxInfo{{ID: "box-1", State: sdkboxlite.StateConfigured}},
	}

	service := newSyncServiceForTest(server, reader)
	if err := service.PerformSync(context.Background()); err != nil {
		t.Fatalf("PerformSync: %v", err)
	}

	if state := api.updates["/box/box-1/state"]; state != "" {
		t.Fatalf("stale configured snapshot regressed started box to %q", state)
	}
}

func TestPerformSyncStillReconcilesStartedBoxesWhenTransitionalQueryIsRejected(t *testing.T) {
	api := &runnerAPIStub{
		rejectTransitional: true,
		startedBoxes: []map[string]any{
			remoteBox("box-gone", apiclient.BOXSTATE_STARTED),
		},
	}
	server := httptest.NewServer(api.handler(t))
	defer server.Close()

	reader := &stubBoxReader{
		infos: []sdkboxlite.BoxInfo{{ID: "box-gone", State: sdkboxlite.StateStopped, PID: 0}},
	}

	service := newSyncServiceForTest(server, reader)
	if err := service.PerformSync(context.Background()); err != nil {
		t.Fatalf("PerformSync must not fail when the transitional query is rejected: %v", err)
	}

	if api.transitionalRequests == 0 {
		t.Fatal("transitional query was never attempted")
	}
	if got := api.updates["/box/box-gone/state"]; got != string(apiclient.BOXSTATE_STOPPED) {
		t.Fatalf("stopped box reported as %q, want %q", got, apiclient.BOXSTATE_STOPPED)
	}
	body := api.updateBodies["/box/box-gone/state"]
	for _, field := range []string{"cpu", "memoryMib", "disk"} {
		if _, sent := body[field]; sent {
			t.Errorf("state-only update must omit %s: %#v", field, body)
		}
	}
}

// The API no longer sends the Daytona-era `public` and `networkBlockAll` box
// fields. A runner on this client must still read boxes without them.
func TestGetRemoteBoxStatesDecodesBoxWithoutDeprecatedNetworkFlags(t *testing.T) {
	box := remoteBox("box-1", apiclient.BOXSTATE_STARTED)
	delete(box, "public")
	delete(box, "networkBlockAll")
	api := &runnerAPIStub{startedBoxes: []map[string]any{box}}
	server := httptest.NewServer(api.handler(t))
	defer server.Close()

	states, err := newSyncServiceForTest(server, &stubBoxReader{}).GetRemoteBoxStates(context.Background())
	if err != nil {
		t.Fatalf("box without deprecated network flags rejected: %v", err)
	}
	if states["box-1"] != apiclient.BOXSTATE_STARTED {
		t.Fatalf("box-1 state = %q, want %q", states["box-1"], apiclient.BOXSTATE_STARTED)
	}
}

func TestPerformSyncPushesResourceDriftForStartedBox(t *testing.T) {
	api := &runnerAPIStub{
		startedBoxes: []map[string]any{remoteBox("box-1", apiclient.BOXSTATE_STARTED)},
	}
	server := httptest.NewServer(api.handler(t))
	defer server.Close()

	reader := &stubBoxReader{
		infos: []sdkboxlite.BoxInfo{{
			ID:         "box-1",
			State:      sdkboxlite.StateRunning,
			CPUs:       4,
			MemoryMiB:  2048,
			DiskSizeGB: 20,
		}},
	}

	service := newSyncServiceForTest(server, reader)
	if err := service.PerformSync(context.Background()); err != nil {
		t.Fatalf("PerformSync: %v", err)
	}

	body := api.updateBodies["/box/box-1/state"]
	if body == nil {
		t.Fatal("expected PUT /box/box-1/state for resource drift")
	}
	if body["state"] != string(apiclient.BOXSTATE_STARTED) || body["cpu"] != float64(4) || body["memoryMib"] != float64(2048) || body["disk"] != float64(20) {
		t.Fatalf("unexpected spec sync payload: %#v", body)
	}
}

func TestPerformSyncRechecksResourceDriftAfterResize(t *testing.T) {
	resized := remoteBox("resized", apiclient.BOXSTATE_STARTED)
	resized["cpu"] = 4
	api := &runnerAPIStub{startedBoxes: []map[string]any{resized, remoteBox("drifted", apiclient.BOXSTATE_STARTED)}}
	reader := &stubBoxReader{infos: []sdkboxlite.BoxInfo{
		{ID: "resized", State: sdkboxlite.StateRunning, CPUs: 2},
		{ID: "drifted", State: sdkboxlite.StateRunning, CPUs: 2},
	}}
	handler := api.handler(t)
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Query().Get("states") == string(apiclient.BOXSTATE_STARTED) {
			// Both resizes finished after the first inventory. Only one reached the API.
			reader.infos[0].CPUs = 4
			reader.infos[1].CPUs = 6
		}
		handler.ServeHTTP(w, r)
	}))
	defer server.Close()

	if err := newSyncServiceForTest(server, reader).PerformSync(t.Context()); err != nil {
		t.Fatal(err)
	}
	if body := api.updateBodies["/box/resized/state"]; body != nil {
		t.Fatalf("already converged resize was overwritten: %v", body)
	}
	if cpu := api.updateBodies["/box/drifted/state"]["cpu"]; cpu != float64(6) {
		t.Fatalf("reported CPU = %v, want fresh value 6", cpu)
	}
	if reader.lists != 2 {
		t.Fatalf("inventory reads for two mismatches = %d, want 2", reader.lists)
	}
}

func TestPerformSyncRetriesStoppedBoxUntilUpdateSucceeds(t *testing.T) {
	api := &runnerAPIStub{stoppedBoxes: []map[string]any{remoteBox("stopped", apiclient.BOXSTATE_STOPPED)}}
	handler := api.handler(t)
	puts := 0
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method == http.MethodPut {
			puts++
			if puts == 1 {
				w.WriteHeader(http.StatusServiceUnavailable)
				return
			}
		}
		handler.ServeHTTP(w, r)
	}))
	defer server.Close()
	reader := &stubBoxReader{infos: []sdkboxlite.BoxInfo{{ID: "stopped", State: sdkboxlite.StateStopped, CPUs: 2}}}
	service := newSyncServiceForTest(server, reader)

	for cycle, want := range []int{1, 2, 2} {
		if err := service.PerformSync(t.Context()); err != nil {
			t.Fatal(err)
		}
		if api.stoppedRequests != want || puts != want {
			t.Fatalf("cycle %d: STOPPED queries = %d, PUTs = %d, want %d each", cycle+1, api.stoppedRequests, puts, want)
		}
	}
	if cpu := api.updateBodies["/box/stopped/state"]["cpu"]; cpu != float64(2) {
		t.Fatalf("retried CPU = %v, want 2", cpu)
	}
}

func TestPerformSyncReconcilesStoppedBoxResourcesOnceAtStartup(t *testing.T) {
	api := &runnerAPIStub{
		startedBoxes: []map[string]any{},
		stoppedBoxes: []map[string]any{remoteBox("box-stopped", apiclient.BOXSTATE_STOPPED)},
	}
	server := httptest.NewServer(api.handler(t))
	defer server.Close()

	reader := &stubBoxReader{
		infos: []sdkboxlite.BoxInfo{{
			ID:         "box-stopped",
			State:      sdkboxlite.StateStopped,
			CPUs:       2,
			MemoryMiB:  2048,
			DiskSizeGB: 25,
		}},
	}

	service := newSyncServiceForTest(server, reader)
	if err := service.PerformSync(context.Background()); err != nil {
		t.Fatalf("initial PerformSync: %v", err)
	}

	if api.stoppedRequests != 1 {
		t.Fatalf("stopped query count after startup sync = %d, want 1", api.stoppedRequests)
	}
	if !slices.Equal(api.stoppedSkipReconciling, []string{"true"}) {
		t.Fatalf("stopped query skipReconcilingBoxes = %v, want [true]", api.stoppedSkipReconciling)
	}
	body := api.updateBodies["/box/box-stopped/state"]
	if body == nil {
		t.Fatal("expected PUT /box/box-stopped/state for stopped resource drift")
	}
	if body["state"] != string(apiclient.BOXSTATE_STOPPED) || body["cpu"] != float64(2) || body["memoryMib"] != float64(2048) || body["disk"] != float64(25) {
		t.Fatalf("unexpected stopped spec sync payload: %#v", body)
	}

	// Subsequent periodic ticks must not re-query STOPPED boxes.
	delete(api.updateBodies, "/box/box-stopped/state")
	if err := service.PerformSync(context.Background()); err != nil {
		t.Fatalf("second PerformSync: %v", err)
	}
	if api.stoppedRequests != 1 {
		t.Fatalf("stopped query count after second sync = %d, want 1", api.stoppedRequests)
	}
	if api.updateBodies["/box/box-stopped/state"] != nil {
		t.Fatalf("stopped box should not be re-synced on periodic tick: %#v", api.updateBodies["/box/box-stopped/state"])
	}
}

func TestGetRemoteBoxStatesQueriesErrorWithSkipReconcilingFalse(t *testing.T) {
	api := &runnerAPIStub{
		startedBoxes: []map[string]any{},
		transitionalBoxes: []map[string]any{
			remoteBox("box-err", apiclient.BOXSTATE_ERROR),
		},
	}
	server := httptest.NewServer(api.handler(t))
	defer server.Close()

	states, err := newSyncServiceForTest(server, &stubBoxReader{}).GetRemoteBoxStates(t.Context())
	if err != nil {
		t.Fatalf("GetRemoteBoxStates: %v", err)
	}
	if states["box-err"] != apiclient.BOXSTATE_ERROR {
		t.Fatalf("box-err state = %q, want %q", states["box-err"], apiclient.BOXSTATE_ERROR)
	}
	if len(api.transitionalStates) != 1 {
		t.Fatalf("transitional queries = %d, want 1", len(api.transitionalStates))
	}
	gotStates := strings.Split(api.transitionalStates[0], ",")
	for _, want := range []string{
		string(apiclient.BOXSTATE_CREATING),
		string(apiclient.BOXSTATE_STARTING),
		string(apiclient.BOXSTATE_ERROR),
	} {
		if !slices.Contains(gotStates, want) {
			t.Errorf("transitional states query %q missing %q", api.transitionalStates[0], want)
		}
	}
	if !slices.Equal(api.transitionalSkipReconciling, []string{"false"}) {
		t.Fatalf("transitional skipReconcilingBoxes = %v, want [false]", api.transitionalSkipReconciling)
	}
}

func TestPerformSyncReconcilesErrorBoxOnlyForStoppedOrStartedWithStartedAt(t *testing.T) {
	startedAt := time.Now()
	tests := []struct {
		name      string
		infos     []sdkboxlite.BoxInfo
		pending   map[string]blclient.PulledImage
		wantSent  bool
		wantState apiclient.BoxState
	}{
		{
			name:      "Stopped reconciles to STOPPED",
			infos:     []sdkboxlite.BoxInfo{{ID: "box-1", State: sdkboxlite.StateStopped}},
			wantSent:  true,
			wantState: apiclient.BOXSTATE_STOPPED,
		},
		{
			name:      "Running with StartedAt reconciles to STARTED",
			infos:     []sdkboxlite.BoxInfo{{ID: "box-1", State: sdkboxlite.StateRunning, PID: 42, StartedAt: startedAt}},
			wantSent:  true,
			wantState: apiclient.BOXSTATE_STARTED,
		},
		{
			name:      "Paused with StartedAt reconciles to STARTED",
			infos:     []sdkboxlite.BoxInfo{{ID: "box-1", State: sdkboxlite.StatePaused, PID: 42, StartedAt: startedAt}},
			wantSent:  true,
			wantState: apiclient.BOXSTATE_STARTED,
		},
		{
			name:     "Running without StartedAt is skipped",
			infos:    []sdkboxlite.BoxInfo{{ID: "box-1", State: sdkboxlite.StateRunning, PID: 42}},
			wantSent: false,
		},
		{
			name:     "Paused without StartedAt is skipped",
			infos:    []sdkboxlite.BoxInfo{{ID: "box-1", State: sdkboxlite.StatePaused, PID: 42}},
			wantSent: false,
		},
		{
			name:     "Stopping is skipped",
			infos:    []sdkboxlite.BoxInfo{{ID: "box-1", State: sdkboxlite.StateStopping}},
			wantSent: false,
		},
		{
			name:     "Configured is skipped",
			infos:    []sdkboxlite.BoxInfo{{ID: "box-1", State: sdkboxlite.StateConfigured}},
			wantSent: false,
		},
		{
			name:     "Failed is skipped",
			infos:    []sdkboxlite.BoxInfo{{ID: "box-1", State: sdkboxlite.StateFailed}},
			pending:  map[string]blclient.PulledImage{"box-1": {Digest: "sha256:abc", SizeBytes: 123}},
			wantSent: false,
		},
		{
			name:     "Unknown is skipped",
			infos:    []sdkboxlite.BoxInfo{{ID: "box-1", State: sdkboxlite.StateUnknown}},
			wantSent: false,
		},
		{
			name:     "NotFound (absent locally) is skipped",
			infos:    nil,
			wantSent: false,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			api := &runnerAPIStub{
				startedBoxes: []map[string]any{},
				transitionalBoxes: []map[string]any{
					remoteBox("box-1", apiclient.BOXSTATE_ERROR),
				},
			}
			server := httptest.NewServer(api.handler(t))
			defer server.Close()

			service := newSyncServiceForTest(server, &stubBoxReader{infos: tt.infos, pending: tt.pending})
			if err := service.PerformSync(t.Context()); err != nil {
				t.Fatalf("PerformSync: %v", err)
			}

			sentState, sent := api.updates["/box/box-1/state"]
			if sent != tt.wantSent {
				t.Fatalf("state update sent = %v (%q), want %v", sent, sentState, tt.wantSent)
			}
			if tt.wantSent && sentState != string(tt.wantState) {
				t.Fatalf("reported state = %q, want %q", sentState, tt.wantState)
			}
		})
	}
}

func TestPerformSyncDowngradesOldAPIBadRequestForErrorBoxWithoutDisruptingOtherBoxes(t *testing.T) {
	tests := []struct {
		name           string
		errorBoxStatus int
		wantErrorLog   bool
	}{
		{
			name:           "old API 400 logs below Error and continues syncing",
			errorBoxStatus: http.StatusBadRequest,
			wantErrorLog:   false,
		},
		{
			name:           "500 on error box still logs at Error",
			errorBoxStatus: http.StatusInternalServerError,
			wantErrorLog:   true,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			api := &runnerAPIStub{
				startedBoxes: []map[string]any{
					remoteBox("box-normal", apiclient.BOXSTATE_STARTED),
				},
				transitionalBoxes: []map[string]any{
					remoteBox("box-err", apiclient.BOXSTATE_ERROR),
				},
			}
			baseHandler := api.handler(t)
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				if r.Method == http.MethodPut && r.URL.Path == "/box/box-err/state" {
					w.Header().Set("Content-Type", "application/json")
					w.WriteHeader(tt.errorBoxStatus)
					_, _ = w.Write([]byte(`{"statusCode":400,"message":"Cannot update state from error"}`))
					return
				}
				baseHandler.ServeHTTP(w, r)
			}))
			defer server.Close()

			reader := &stubBoxReader{
				infos: []sdkboxlite.BoxInfo{
					{ID: "box-err", State: sdkboxlite.StateStopped},
					{ID: "box-normal", State: sdkboxlite.StateStopped},
				},
			}

			var logBuf bytes.Buffer
			service := newSyncServiceForTest(server, reader)
			service.log = slog.New(slog.NewJSONHandler(&logBuf, &slog.HandlerOptions{Level: slog.LevelDebug}))

			if err := service.PerformSync(t.Context()); err != nil {
				t.Fatalf("PerformSync: %v", err)
			}

			if got := api.updates["/box/box-normal/state"]; got != string(apiclient.BOXSTATE_STOPPED) {
				t.Fatalf("box-normal state update = %q, want %q", got, apiclient.BOXSTATE_STOPPED)
			}

			var sawErrorLog, sawDowngradedLog bool
			for _, line := range strings.Split(strings.TrimSpace(logBuf.String()), "\n") {
				if line == "" {
					continue
				}
				var record map[string]any
				if err := json.Unmarshal([]byte(line), &record); err != nil {
					t.Fatalf("parse log line %q: %v", line, err)
				}
				if record["boxId"] != "box-err" {
					continue
				}
				level, _ := record["level"].(string)
				if level == "ERROR" {
					sawErrorLog = true
				}
				if level == "WARN" || level == "DEBUG" {
					sawDowngradedLog = true
				}
			}

			if sawErrorLog != tt.wantErrorLog {
				t.Fatalf("box-err ERROR log = %v, want %v; logs:\n%s", sawErrorLog, tt.wantErrorLog, logBuf.String())
			}
			if !tt.wantErrorLog && !sawDowngradedLog {
				t.Fatalf("expected WARN or DEBUG log for old-API 400 on box-err; logs:\n%s", logBuf.String())
			}
		})
	}
}
