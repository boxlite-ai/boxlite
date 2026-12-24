// SPDX-License-Identifier: AGPL-3.0-only

// Package boxmetrics samples running Boxes independently of Runner host health.
package boxmetrics

import (
	"bytes"
	"context"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"strings"
	"sync"
	"time"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	common "go.opentelemetry.io/proto/otlp/common/v1"
	metrics "go.opentelemetry.io/proto/otlp/metrics/v1"
	resource "go.opentelemetry.io/proto/otlp/resource/v1"
	"google.golang.org/protobuf/proto"
)

const interval = 30 * time.Second
const batchSize = 128

type Source interface {
	ListInfo(context.Context) ([]sdk.BoxInfo, error)
	BoxMetrics(context.Context, string) (*sdk.BoxMetrics, error)
}

// Start uses a dedicated, trusted internal endpoint. Never send the Runner
// credential to a user-configurable telemetry destination.
func Start(parent context.Context, src Source, endpoint, token string) func() {
	return startWithInterval(parent, src, endpoint, token, interval)
}

func startWithInterval(parent context.Context, src Source, endpoint, token string, tickInterval time.Duration) func() {
	if endpoint == "" || token == "" {
		return func() {}
	}
	ctx, cancel := context.WithCancel(parent)
	queue := make(chan []byte, 8)
	done := make(chan struct{})
	go func() {
		defer close(queue)
		ticker := time.NewTicker(tickInterval)
		defer ticker.Stop()
		sampleRounds(ctx, src, ticker.C, queue)
	}()
	go func() {
		defer close(done)
		for batch := range queue {
			if ctx.Err() != nil {
				continue
			}
			if err := deliver(ctx, endpoint, token, batch); err != nil {
				slog.Warn("Dropped Box metrics batch", "error", err)
			}
		}
	}()
	var once sync.Once
	return func() {
		once.Do(func() {
			cancel()
			select {
			case <-done:
			case <-time.After(3 * time.Second):
				slog.Warn("Box metrics sampler did not finish draining before shutdown deadline")
			}
		})
	}
}

func sampleRounds(ctx context.Context, src Source, ticks <-chan time.Time, queue chan<- []byte) {
	for {
		select {
		case <-ctx.Done():
			return
		case _, ok := <-ticks:
			if !ok {
				return
			}
		}
		round, cancel := context.WithTimeout(ctx, interval)
		collect(round, src, queue)
		cancel()
	}
}

func collect(ctx context.Context, src Source, queue chan<- []byte) {
	boxes, err := src.ListInfo(ctx)
	if err != nil {
		slog.Warn("Box metrics inventory failed", "error", err)
		return
	}
	var batch metrics.MetricsData
	flush := func() {
		if len(batch.ResourceMetrics) == 0 {
			return
		}
		data, err := proto.Marshal(&batch)
		batch.ResourceMetrics = nil
		if err != nil {
			slog.Warn("Invalid Box metrics batch", "error", err)
			return
		}
		select {
		case queue <- data:
		default:
			slog.Warn("Box metrics queue full, dropped batch")
		}
	}
	results := make(chan *metrics.ResourceMetrics, 16)
	pending := 0
	receive := func() {
		if r := <-results; r != nil {
			batch.ResourceMetrics = append(batch.ResourceMetrics, r)
		}
		pending--
		if len(batch.ResourceMetrics) == batchSize {
			flush()
		}
	}
	for _, box := range boxes {
		if ctx.Err() != nil {
			break
		}
		if !box.Running || box.Name == "" || len(box.Name) > 128 {
			continue
		}
		if pending == cap(results) {
			receive()
		}
		pending++
		go func() {
			reading, err := src.BoxMetrics(ctx, box.Name)
			if err != nil || reading == nil {
				results <- nil
				return
			}
			results <- encode(box.Name, reading.RunnerResponse(), time.Now())
		}()
	}
	for pending > 0 {
		receive()
	}
	flush()
}

func encode(id string, m sdk.BoxMetricsResponse, at time.Time) *metrics.ResourceMetrics {
	scope := &metrics.ScopeMetrics{Scope: &common.InstrumentationScope{Name: "boxlite.runner.box_metric.v1"}}
	add := func(name string, p *metrics.NumberDataPoint, counter bool) {
		p.TimeUnixNano = uint64(at.UnixNano())
		points := []*metrics.NumberDataPoint{p}
		metric := &metrics.Metric{Name: name}
		if counter {
			metric.Data = &metrics.Metric_Sum{Sum: &metrics.Sum{DataPoints: points, IsMonotonic: true, AggregationTemporality: metrics.AggregationTemporality_AGGREGATION_TEMPORALITY_CUMULATIVE}}
		} else {
			metric.Data = &metrics.Metric_Gauge{Gauge: &metrics.Gauge{DataPoints: points}}
		}
		scope.Metrics = append(scope.Metrics, metric)
	}
	if m.CPUPercent != nil {
		add("cpu_percent", &metrics.NumberDataPoint{Value: &metrics.NumberDataPoint_AsDouble{AsDouble: *m.CPUPercent}}, false)
	}
	for _, f := range []struct {
		name    string
		value   *uint64
		counter bool
	}{
		{"memory_bytes", m.MemoryBytes, false}, {"memory_total_bytes", m.MemoryTotalBytes, false},
		{"disk_used_bytes", m.DiskUsedBytes, false}, {"disk_total_bytes", m.DiskTotalBytes, false},
		{"network_bytes_sent", m.NetworkBytesSent, true}, {"network_bytes_received", m.NetworkBytesRecv, true},
	} {
		if f.value != nil && *f.value <= 1<<63-1 {
			add(f.name, &metrics.NumberDataPoint{Value: &metrics.NumberDataPoint_AsInt{AsInt: int64(*f.value)}}, f.counter)
		}
	}
	if len(scope.Metrics) == 0 {
		return nil
	}
	return &metrics.ResourceMetrics{
		Resource:     &resource.Resource{Attributes: []*common.KeyValue{{Key: "box.id", Value: &common.AnyValue{Value: &common.AnyValue_StringValue{StringValue: id}}}}},
		ScopeMetrics: []*metrics.ScopeMetrics{scope},
	}
}

var client = &http.Client{Timeout: 12 * time.Second, CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse }}

func deliver(ctx context.Context, endpoint, token string, body []byte) error {
	var last error
	for attempt := 0; attempt < 3; attempt++ {
		if attempt > 0 {
			select {
			case <-ctx.Done():
				return ctx.Err()
			case <-time.After(time.Duration(attempt) * time.Second):
			}
		}
		req, err := http.NewRequestWithContext(ctx, http.MethodPost, strings.TrimRight(endpoint, "/")+"/v1/metrics", bytes.NewReader(body))
		if err != nil {
			return err
		}
		req.Header.Set("Authorization", "Bearer "+token)
		req.Header.Set("X-BoxLite-Metrics", "v1")
		req.Header.Set("Content-Type", "application/x-protobuf")
		res, err := client.Do(req)
		if err != nil {
			last = err
			continue
		}
		_, _ = io.Copy(io.Discard, io.LimitReader(res.Body, 4096))
		res.Body.Close()
		if res.StatusCode == http.StatusOK {
			return nil
		}
		last = fmt.Errorf("collector returned %d", res.StatusCode)
		if res.StatusCode < 500 && res.StatusCode != 429 {
			break
		}
	}
	return last
}
