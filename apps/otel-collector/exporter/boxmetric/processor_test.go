// SPDX-License-Identifier: AGPL-3.0-only
package boxmetric

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"go.opentelemetry.io/collector/client"
	"go.opentelemetry.io/collector/consumer"
	"go.opentelemetry.io/collector/pdata/pcommon"
	"go.opentelemetry.io/collector/pdata/pmetric"
	"go.opentelemetry.io/collector/processor"
)

func TestBoxMetricIsolation(t *testing.T) {
	var writes []map[string]any
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/runners/me/box-metric-owners" {
			if r.Header.Get("Authorization") != "Bearer runner" {
				w.WriteHeader(401)
				return
			}
			w.Write([]byte(`{"a":"org"}`))
			return
		}
		if !strings.Contains(r.URL.Query().Get("query"), "otel.box_metric") || r.Header.Get("Authorization") != "" {
			t.Errorf("unexpected sink request")
		}
		var row map[string]any
		if err := json.NewDecoder(r.Body).Decode(&row); err != nil {
			t.Error(err)
		}
		writes = append(writes, row)
	}))
	defer server.Close()
	forwarded := 0
	next, _ := consumer.NewMetrics(func(context.Context, pmetric.Metrics) error { forwarded++; return nil })
	cfg := &Config{API: server.URL, Endpoint: server.URL}
	p, err := create(t.Context(), processor.Settings{}, cfg, next)
	if err != nil {
		t.Fatal(err)
	}
	md := pmetric.NewMetrics()
	for _, id := range []string{"a", "other"} {
		r := md.ResourceMetrics().AppendEmpty()
		r.Resource().Attributes().PutStr("box.id", id)
		r.Resource().Attributes().PutStr("organization_id", "forged")
		s := r.ScopeMetrics().AppendEmpty()
		s.Scope().SetName("boxlite.runner.box_metric.v1")
		m := s.Metrics().AppendEmpty()
		m.SetName("memory_bytes")
		dp := m.SetEmptyGauge().DataPoints().AppendEmpty()
		dp.SetTimestamp(pcommon.NewTimestampFromTime(time.Now()))
		dp.SetIntValue(0)
	}
	ctx := func(token string) context.Context {
		return client.NewContext(t.Context(), client.Info{Metadata: client.NewMetadata(map[string][]string{"x-boxlite-metrics": {"v1"}, "authorization": {token}})})
	}
	if err := p.ConsumeMetrics(t.Context(), md); err != nil || forwarded != 1 {
		t.Fatal("ordinary telemetry blocked")
	}
	if err := p.ConsumeMetrics(ctx("Bearer invalid"), md); err == nil {
		t.Fatal("unauthorized request accepted")
	}
	if err := p.ConsumeMetrics(ctx("Bearer runner"), md); err != nil {
		t.Fatal(err)
	}
	if forwarded != 1 || len(writes) != 1 || writes[0]["organization_id"] != "org" || writes[0]["memory_bytes"] != float64(0) || writes[0]["cpu_percent"] != nil {
		t.Fatalf("unexpected writes %v", writes)
	}
	md.ResourceMetrics().At(0).ScopeMetrics().At(0).Metrics().At(0).SetName("unexpected")
	if err := p.ConsumeMetrics(ctx("Bearer runner"), md); err == nil || len(writes) != 1 {
		t.Fatal("invalid batch accepted")
	}
}
