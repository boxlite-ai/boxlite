// SPDX-License-Identifier: AGPL-3.0-only
package boxmetrics

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"sync/atomic"
	"testing"
	"time"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	metrics "go.opentelemetry.io/proto/otlp/metrics/v1"
	"google.golang.org/protobuf/proto"
)

type fakeSource struct{ reads atomic.Int32 }

func (*fakeSource) ListInfo(context.Context) ([]sdk.BoxInfo, error) {
	return []sdk.BoxInfo{{Name: "paused"}, {Name: "stopped"}, {Name: "unavailable", Running: true}, {Name: "public", ID: "native", Running: true}}, nil
}
func (s *fakeSource) BoxMetrics(_ context.Context, id string) (*sdk.BoxMetrics, error) {
	s.reads.Add(1)
	if id != "public" {
		return nil, errors.New("box stopped")
	}
	return &sdk.BoxMetrics{DiskUsedBytes: new(uint64)}, nil
}

type manyBoxesSource struct{ count int }

func (s *manyBoxesSource) ListInfo(context.Context) ([]sdk.BoxInfo, error) {
	out := make([]sdk.BoxInfo, s.count)
	for i := range out {
		out[i] = sdk.BoxInfo{Name: fmt.Sprintf("box-%03d", i), Running: true}
	}
	return out, nil
}
func (*manyBoxesSource) BoxMetrics(context.Context, string) (*sdk.BoxMetrics, error) {
	v := uint64(42)
	return &sdk.BoxMetrics{DiskUsedBytes: &v}, nil
}

func TestBoxMetricRounds(t *testing.T) {
	source := new(fakeSource)
	batches := make(chan []byte, 2)
	ticks := make(chan time.Time, 2)
	for range 2 {
		ticks <- time.Now()
	}
	close(ticks)
	sampleRounds(t.Context(), source, ticks, batches)
	if source.reads.Load() != 4 || len(batches) != 2 {
		t.Fatalf("reads=%d batches=%d", source.reads.Load(), len(batches))
	}
	for range 2 {
		var data metrics.MetricsData
		if err := proto.Unmarshal(<-batches, &data); err != nil {
			t.Fatal(err)
		}
		if len(data.ResourceMetrics) != 1 {
			t.Fatal(&data)
		}
		r := data.ResourceMetrics[0]
		if r.Resource.Attributes[0].Value.GetStringValue() != "public" {
			t.Fatal(r)
		}
		points := r.ScopeMetrics[0].Metrics
		if len(points) != 1 || points[0].Name != "disk_used_bytes" || points[0].GetGauge().DataPoints[0].GetAsInt() != 0 {
			t.Fatal(r)
		}
	}
}

func TestBoxMetricEncodeAllSevenReadings(t *testing.T) {
	cpu := 33.5
	mem, memTotal, disk, diskTotal, rx, tx := uint64(100), uint64(200), uint64(300), uint64(400), uint64(500), uint64(600)
	rm := encode("box-1", sdk.BoxMetricsResponse{
		CPUPercent:       &cpu,
		MemoryBytes:      &mem,
		MemoryTotalBytes: &memTotal,
		DiskUsedBytes:    &disk,
		DiskTotalBytes:   &diskTotal,
		NetworkBytesSent: &rx,
		NetworkBytesRecv: &tx,
	}, time.Unix(1700000000, 0))
	if rm == nil || len(rm.ScopeMetrics[0].Metrics) != 7 {
		t.Fatalf("expected 7 metrics, got %v", rm)
	}
	byName := map[string]*metrics.Metric{}
	for _, m := range rm.ScopeMetrics[0].Metrics {
		byName[m.Name] = m
	}
	if byName["cpu_percent"].GetGauge().DataPoints[0].GetAsDouble() != 33.5 {
		t.Fatalf("bad cpu_percent: %v", byName["cpu_percent"])
	}
	for _, counterName := range []string{"network_bytes_sent", "network_bytes_received"} {
		sum := byName[counterName].GetSum()
		if sum == nil || !sum.IsMonotonic || sum.AggregationTemporality != metrics.AggregationTemporality_AGGREGATION_TEMPORALITY_CUMULATIVE {
			t.Fatalf("expected cumulative monotonic sum for %s, got %v", counterName, byName[counterName])
		}
	}
	if encode("empty", sdk.BoxMetricsResponse{}, time.Now()) != nil {
		t.Fatal("expected nil ResourceMetrics when all fields are absent")
	}
}

func TestBoxMetricBatchSplitAndFullQueueDrop(t *testing.T) {
	queue := make(chan []byte, 4)
	collect(t.Context(), &manyBoxesSource{count: 130}, queue)
	if len(queue) != 2 {
		t.Fatalf("expected 2 batches for 130 boxes, got %d", len(queue))
	}
	var first, second metrics.MetricsData
	if err := proto.Unmarshal(<-queue, &first); err != nil {
		t.Fatal(err)
	}
	if err := proto.Unmarshal(<-queue, &second); err != nil {
		t.Fatal(err)
	}
	if len(first.ResourceMetrics) != 128 || len(second.ResourceMetrics) != 2 {
		t.Fatalf("unexpected batch sizes %d, %d", len(first.ResourceMetrics), len(second.ResourceMetrics))
	}

	// Full queue drops without blocking.
	full := make(chan []byte, 1)
	full <- []byte("occupied")
	collect(t.Context(), &manyBoxesSource{count: 5}, full)
	if len(full) != 1 {
		t.Fatalf("expected full queue unchanged, got %d", len(full))
	}
}

func TestBoxMetricDeliveryRetryAndRedirectPolicy(t *testing.T) {
	// Transient 503 retries and succeeds.
	var calls atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		b, _ := io.ReadAll(r.Body)
		if r.URL.Path != "/v1/metrics" || r.Header.Get("Authorization") != "Bearer test" ||
			r.Header.Get("X-BoxLite-Metrics") != "v1" || !bytes.Equal(b, []byte("sample")) {
			t.Errorf("bad upload %s headers=%v", r.URL.Path, r.Header)
		}
		if calls.Add(1) == 1 {
			w.WriteHeader(http.StatusServiceUnavailable)
		}
	}))
	defer server.Close()
	if err := deliver(t.Context(), server.URL, "test", []byte("sample")); err != nil || calls.Load() != 2 {
		t.Fatalf("calls=%d error=%v", calls.Load(), err)
	}

	// Permanent 400 stops after 1 attempt without retrying.
	var badCalls atomic.Int32
	badServer := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		badCalls.Add(1)
		w.WriteHeader(http.StatusBadRequest)
	}))
	defer badServer.Close()
	if err := deliver(t.Context(), badServer.URL, "test", []byte("sample")); err == nil || badCalls.Load() != 1 {
		t.Fatalf("expected 1 attempt on 400, got calls=%d err=%v", badCalls.Load(), err)
	}

	// 302 redirect is NOT followed (Bearer token must not leak).
	var redirectTargetCalls atomic.Int32
	target := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		redirectTargetCalls.Add(1)
		w.WriteHeader(http.StatusOK)
	}))
	defer target.Close()
	redirector := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		http.Redirect(w, r, target.URL, http.StatusFound)
	}))
	defer redirector.Close()
	if err := deliver(t.Context(), redirector.URL, "test", []byte("sample")); err == nil || redirectTargetCalls.Load() != 0 {
		t.Fatalf("redirect must not be followed: targetCalls=%d err=%v", redirectTargetCalls.Load(), err)
	}

	// Start with empty endpoint or token is a safe no-op; idempotent stop works.
	Start(t.Context(), new(fakeSource), "", "token")()
	stop := Start(t.Context(), new(fakeSource), server.URL, "test")
	stop()
	stop()
}

type failingInventorySource struct{}

func (*failingInventorySource) ListInfo(context.Context) ([]sdk.BoxInfo, error) {
	return nil, errors.New("inventory unavailable")
}
func (*failingInventorySource) BoxMetrics(context.Context, string) (*sdk.BoxMetrics, error) {
	return nil, nil
}

func TestBoxMetricStartEndToEndAndEdgeCases(t *testing.T) {
	// End-to-end Start loop delivers at least one batch and shuts down cleanly.
	delivered := make(chan struct{}, 4)
	okServer := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		select {
		case delivered <- struct{}{}:
		default:
		}
		w.WriteHeader(http.StatusOK)
	}))
	defer okServer.Close()

	stop := startWithInterval(t.Context(), new(fakeSource), okServer.URL, "tok", 5*time.Millisecond)
	select {
	case <-delivered:
	case <-time.After(2 * time.Second):
		t.Fatal("timed out waiting for Start loop delivery")
	}
	stop()

	// Delivery failure inside Start logs warning and drops without blocking shutdown.
	errReceived := make(chan struct{}, 4)
	failServer := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		select {
		case errReceived <- struct{}{}:
		default:
		}
		w.WriteHeader(http.StatusBadRequest)
	}))
	defer failServer.Close()
	stopFail := startWithInterval(t.Context(), new(fakeSource), failServer.URL, "tok", 5*time.Millisecond)
	select {
	case <-errReceived:
	case <-time.After(2 * time.Second):
		t.Fatal("timed out waiting for failed Start loop attempt")
	}
	stopFail()

	// sampleRounds exits on context cancellation.
	cancelCtx, cancel := context.WithCancel(t.Context())
	cancel()
	sampleRounds(cancelCtx, new(fakeSource), make(chan time.Time), make(chan []byte, 1))

	// collect handles ListInfo error and pre-canceled context cleanly.
	queue := make(chan []byte, 2)
	collect(t.Context(), new(failingInventorySource), queue)
	collect(cancelCtx, new(fakeSource), queue)
	if len(queue) != 0 {
		t.Fatalf("expected 0 batches, got %d", len(queue))
	}

	// deliver handles invalid URL, transport failure, and canceled retry backoff.
	if err := deliver(t.Context(), "http://[::1]:namedport", "tok", []byte("x")); err == nil {
		t.Fatal("expected error for invalid URL")
	}
	dead := httptest.NewServer(http.HandlerFunc(func(http.ResponseWriter, *http.Request) {}))
	deadURL := dead.URL
	dead.Close()
	retryCtx, cancelRetry := context.WithTimeout(t.Context(), 50*time.Millisecond)
	defer cancelRetry()
	if err := deliver(retryCtx, deadURL, "tok", []byte("x")); err == nil {
		t.Fatal("expected error for unreachable endpoint")
	}
}
