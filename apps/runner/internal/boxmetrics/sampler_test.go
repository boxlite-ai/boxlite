// SPDX-License-Identifier: AGPL-3.0-only
package boxmetrics

import (
	"bytes"
	"context"
	"errors"
	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	metrics "go.opentelemetry.io/proto/otlp/metrics/v1"
	"google.golang.org/protobuf/proto"
	"io"
	"net/http"
	"net/http/httptest"
	"sync/atomic"
	"testing"
	"time"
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

func TestBoxMetricDelivery(t *testing.T) {
	var calls atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		b, _ := io.ReadAll(r.Body)
		if r.URL.Path != "/v1/metrics" || r.Header.Get("Authorization") != "Bearer test" || !bytes.Equal(b, []byte("sample")) {
			t.Errorf("bad upload %s", r.URL.Path)
		}
		if calls.Add(1) == 1 {
			w.WriteHeader(503)
		}
	}))
	defer server.Close()
	if err := deliver(t.Context(), server.URL, "test", []byte("sample")); err != nil || calls.Load() != 2 {
		t.Fatalf("calls=%d error=%v", calls.Load(), err)
	}
}
