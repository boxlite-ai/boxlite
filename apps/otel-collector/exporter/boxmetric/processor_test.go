// SPDX-License-Identifier: AGPL-3.0-only
package boxmetric

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"

	"go.opentelemetry.io/collector/client"
	"go.opentelemetry.io/collector/consumer"
	"go.opentelemetry.io/collector/consumer/consumererror"
	"go.opentelemetry.io/collector/pdata/pcommon"
	"go.opentelemetry.io/collector/pdata/pmetric"
	"go.opentelemetry.io/collector/processor"
)

func runnerCtx(token string) context.Context {
	return client.NewContext(context.Background(), client.Info{
		Metadata: client.NewMetadata(map[string][]string{
			"x-boxlite-metrics": {"v1"},
			"authorization":     {token},
		}),
	})
}

func appendFullBox(md pmetric.Metrics, id string, at time.Time) pmetric.ResourceMetrics {
	r := md.ResourceMetrics().AppendEmpty()
	r.Resource().Attributes().PutStr("box.id", id)
	r.Resource().Attributes().PutStr("organization_id", "forged")
	s := r.ScopeMetrics().AppendEmpty()
	s.Scope().SetName("boxlite.runner.box_metric.v1")
	ts := pcommon.NewTimestampFromTime(at)

	addGaugeDouble := func(name string, v float64) {
		m := s.Metrics().AppendEmpty()
		m.SetName(name)
		dp := m.SetEmptyGauge().DataPoints().AppendEmpty()
		dp.SetTimestamp(ts)
		dp.SetDoubleValue(v)
	}
	addGaugeInt := func(name string, v int64) {
		m := s.Metrics().AppendEmpty()
		m.SetName(name)
		dp := m.SetEmptyGauge().DataPoints().AppendEmpty()
		dp.SetTimestamp(ts)
		dp.SetIntValue(v)
	}
	addCounter := func(name string, v int64) {
		m := s.Metrics().AppendEmpty()
		m.SetName(name)
		sum := m.SetEmptySum()
		sum.SetIsMonotonic(true)
		sum.SetAggregationTemporality(pmetric.AggregationTemporalityCumulative)
		dp := sum.DataPoints().AppendEmpty()
		dp.SetTimestamp(ts)
		dp.SetIntValue(v)
	}

	addGaugeDouble("cpu_percent", 42.5)
	addGaugeInt("memory_bytes", 1024)
	addGaugeInt("memory_total_bytes", 4096)
	addGaugeInt("disk_used_bytes", 2048)
	addGaugeInt("disk_total_bytes", 8192)
	addCounter("network_bytes_sent", 300)
	addCounter("network_bytes_received", 500)
	return r
}

func TestBoxMetricIsolationAndOwnership(t *testing.T) {
	var mu sync.Mutex
	var writes []map[string]any
	var lastQuery string
	var lastUser, lastKey string
	var clickhouseCalls int
	now := time.Now().UTC().Truncate(time.Millisecond)
	assignedAt := now.Add(-10 * time.Second).UnixMilli()

	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/runners/me/box-metric-owners" {
			if r.Header.Get("Authorization") != "Bearer runner" || r.Header.Get("X-BoxLite-Source") != "runner" {
				w.WriteHeader(http.StatusUnauthorized)
				return
			}
			fmt.Fprintf(w, `{"a":{"organizationId":"org","assignedAtMs":%d},"warm":{"organizationId":"org-new","assignedAtMs":%d}}`,
				assignedAt, now.Add(5*time.Second).UnixMilli())
			return
		}
		if r.Header.Get("Authorization") != "" {
			t.Errorf("runner token leaked to ClickHouse")
		}
		mu.Lock()
		defer mu.Unlock()
		clickhouseCalls++
		lastQuery = r.URL.Query().Get("query")
		lastUser = r.Header.Get("X-ClickHouse-User")
		lastKey = r.Header.Get("X-ClickHouse-Key")
		dec := json.NewDecoder(r.Body)
		for {
			var row map[string]any
			err := dec.Decode(&row)
			if errors.Is(err, io.EOF) {
				break
			}
			if err != nil {
				t.Errorf("decode NDJSON row: %v", err)
				break
			}
			writes = append(writes, row)
		}
	}))
	defer server.Close()

	forwarded := 0
	next, _ := consumer.NewMetrics(func(context.Context, pmetric.Metrics) error { forwarded++; return nil })
	cfg := &Config{API: server.URL, Endpoint: server.URL, Database: "custom_otel", Username: "writer", Password: "secret"}
	p, err := create(t.Context(), processor.Settings{}, cfg, next)
	if err != nil {
		t.Fatal(err)
	}

	// Build a batch with:
	// - "a": owned & sampled after assignment (must be written with all 7 metrics)
	// - "other": unowned by this runner (must NOT be written)
	// - "warm": owned, but sampled BEFORE warm-pool claim assignedAtMs (must NOT be written)
	md := pmetric.NewMetrics()
	appendFullBox(md, "a", now)
	appendFullBox(md, "other", now)
	appendFullBox(md, "warm", now)

	// Ordinary customer OTLP without X-BoxLite-Metrics passes through untouched.
	if err := p.ConsumeMetrics(t.Context(), md); err != nil || forwarded != 1 {
		t.Fatalf("ordinary telemetry blocked: err=%v forwarded=%d", err, forwarded)
	}

	// Unauthorized runner token fails permanently.
	if err := p.ConsumeMetrics(runnerCtx("Bearer invalid"), md); !consumererror.IsPermanent(err) {
		t.Fatalf("expected permanent error for invalid token, got %v", err)
	}

	// Valid runner writes ONLY box "a" (all NDJSON lines read to EOF).
	if err := p.ConsumeMetrics(runnerCtx("Bearer runner"), md); err != nil {
		t.Fatalf("valid batch failed: %v", err)
	}
	mu.Lock()
	defer mu.Unlock()
	if forwarded != 1 || clickhouseCalls != 1 || len(writes) != 1 {
		t.Fatalf("forwarded=%d clickhouseCalls=%d writes=%v", forwarded, clickhouseCalls, writes)
	}
	if !strings.Contains(lastQuery, "INSERT INTO custom_otel.box_metric FORMAT JSONEachRow") || lastUser != "writer" || lastKey != "secret" {
		t.Fatalf("unexpected sink params query=%q user=%q key=%q", lastQuery, lastUser, lastKey)
	}
	got := writes[0]
	if got["organization_id"] != "org" || got["box_id"] != "a" ||
		got["cpu_percent"] != 42.5 || got["memory_bytes"] != float64(1024) ||
		got["memory_total_bytes"] != float64(4096) || got["disk_used_bytes"] != float64(2048) ||
		got["disk_total_bytes"] != float64(8192) || got["network_bytes_sent"] != float64(300) ||
		got["network_bytes_received"] != float64(500) {
		t.Fatalf("unexpected row: %v", got)
	}
}

func TestBoxMetricPartialBatchIsolationAndErrorClassification(t *testing.T) {
	var mu sync.Mutex
	var writes []map[string]any
	var apiStatus = http.StatusOK
	var chCalls int
	now := time.Now().UTC().Truncate(time.Millisecond)

	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/runners/me/box-metric-owners" {
			if apiStatus != http.StatusOK {
				w.WriteHeader(apiStatus)
				return
			}
			fmt.Fprintf(w, `{"good":{"organizationId":"org","assignedAtMs":%d}}`, now.Add(-time.Minute).UnixMilli())
			return
		}
		mu.Lock()
		defer mu.Unlock()
		chCalls++
		dec := json.NewDecoder(r.Body)
		for {
			var row map[string]any
			if err := dec.Decode(&row); errors.Is(err, io.EOF) {
				break
			} else if err != nil {
				t.Errorf("decode: %v", err)
				break
			}
			writes = append(writes, row)
		}
	}))
	defer server.Close()

	next, _ := consumer.NewMetrics(func(context.Context, pmetric.Metrics) error { return nil })
	p, err := create(t.Context(), processor.Settings{}, &Config{API: server.URL, Endpoint: server.URL}, next)
	if err != nil {
		t.Fatal(err)
	}

	// Mixed batch: 1 bad sample (CPU > 100) + 1 valid sample -> valid sample still succeeds.
	mixed := pmetric.NewMetrics()
	bad := appendFullBox(mixed, "bad", now)
	bad.ScopeMetrics().At(0).Metrics().At(0).Gauge().DataPoints().At(0).SetDoubleValue(105.0)
	appendFullBox(mixed, "good", now)
	if err := p.ConsumeMetrics(runnerCtx("Bearer runner"), mixed); err != nil {
		t.Fatalf("mixed batch should isolate bad sample, got err=%v", err)
	}
	if len(writes) != 1 || writes[0]["box_id"] != "good" {
		t.Fatalf("expected only good box written, got %v", writes)
	}

	// All-invalid batch (NaN CPU / future timestamp / wrong counter type) returns permanent error.
	allBad := pmetric.NewMetrics()
	nanBox := appendFullBox(allBad, "nan", now)
	nanBox.ScopeMetrics().At(0).Metrics().At(0).Gauge().DataPoints().At(0).SetDoubleValue(math.NaN())
	futureBox := appendFullBox(allBad, "future", now.Add(5*time.Minute))
	_ = futureBox
	if err := p.ConsumeMetrics(runnerCtx("Bearer runner"), allBad); !consumererror.IsPermanent(err) {
		t.Fatalf("expected permanent error for all-invalid batch, got %v", err)
	}

	// All-unowned batch skips ClickHouse completely.
	unowned := pmetric.NewMetrics()
	appendFullBox(unowned, "unowned-box", now)
	prevCalls := chCalls
	if err := p.ConsumeMetrics(runnerCtx("Bearer runner"), unowned); err != nil {
		t.Fatalf("unowned batch should succeed silently, got %v", err)
	}
	if chCalls != prevCalls {
		t.Fatalf("expected no ClickHouse write for unowned batch")
	}

	// Upstream 503 and 429 return retryable (non-permanent) errors.
	validOnly := pmetric.NewMetrics()
	appendFullBox(validOnly, "good", now)
	for _, code := range []int{http.StatusServiceUnavailable, http.StatusTooManyRequests} {
		apiStatus = code
		err := p.ConsumeMetrics(runnerCtx("Bearer runner"), validOnly)
		if err == nil || consumererror.IsPermanent(err) {
			t.Fatalf("status %d should return retryable error, got %v", code, err)
		}
	}

	// Invalid ClickHouse database name rejected on processor creation.
	if _, err := create(t.Context(), processor.Settings{}, &Config{Database: "otel; DROP TABLE x"}, next); err == nil {
		t.Fatal("expected invalid database name to be rejected")
	}
}
