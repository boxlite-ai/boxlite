// SPDX-License-Identifier: AGPL-3.0-only

// Package boxmetric terminates Runner batches before customer telemetry fan-out.
package boxmetric

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math"
	"net/http"
	"net/url"
	"strings"
	"time"

	"go.opentelemetry.io/collector/client"
	"go.opentelemetry.io/collector/component"
	"go.opentelemetry.io/collector/consumer"
	"go.opentelemetry.io/collector/consumer/consumererror"
	"go.opentelemetry.io/collector/pdata/pmetric"
	"go.opentelemetry.io/collector/processor"
)

type Config struct {
	API      string `mapstructure:"api_url"`
	Endpoint string `mapstructure:"endpoint"`
	Username string `mapstructure:"username"`
	Password string `mapstructure:"password"`
}

func NewFactory() processor.Factory {
	return processor.NewFactory(component.MustNewType("boxmetric"), func() component.Config { return &Config{} },
		processor.WithMetrics(create, component.StabilityLevelAlpha))
}

type router struct {
	component.StartFunc
	component.ShutdownFunc
	consumer.Metrics
}

func create(_ context.Context, _ processor.Settings, raw component.Config, next consumer.Metrics) (processor.Metrics, error) {
	cfg := raw.(*Config)
	route, err := consumer.NewMetrics(func(ctx context.Context, md pmetric.Metrics) error {
		meta := client.FromContext(ctx).Metadata
		marker := meta.Get("x-boxlite-metrics")
		if len(marker) == 0 {
			return next.ConsumeMetrics(ctx, md)
		}
		auth := meta.Get("authorization")
		if len(marker) != 1 || marker[0] != "v1" || len(auth) != 1 || !strings.HasPrefix(auth[0], "Bearer ") {
			return consumererror.NewPermanent(errors.New("invalid Runner credentials"))
		}
		return cfg.store(ctx, md, auth[0])
	})
	return &router{Metrics: route}, err
}

type row map[string]any

func decode(r pmetric.ResourceMetrics, now time.Time) (row, error) {
	id, ok := r.Resource().Attributes().Get("box.id")
	if !ok || id.Str() == "" || len(id.Str()) > 128 || r.ScopeMetrics().Len() != 1 {
		return nil, errors.New("invalid Box resource")
	}
	scope := r.ScopeMetrics().At(0)
	ms := scope.Metrics()
	if scope.Scope().Name() != "boxlite.runner.box_metric.v1" || ms.Len() < 1 || ms.Len() > 7 {
		return nil, errors.New("invalid Box scope")
	}
	out := row{"box_id": id.Str()}
	var at time.Time
	for i := 0; i < ms.Len(); i++ {
		m := ms.At(i)
		key := m.Name()
		if _, exists := out[key]; exists {
			return nil, errors.New("duplicate Box metric")
		}
		var points pmetric.NumberDataPointSlice
		switch key {
		case "network_bytes_sent", "network_bytes_received":
			if m.Type() != pmetric.MetricTypeSum || !m.Sum().IsMonotonic() || m.Sum().AggregationTemporality() != pmetric.AggregationTemporalityCumulative {
				return nil, errors.New("expected cumulative counter")
			}
			points = m.Sum().DataPoints()
		case "cpu_percent", "memory_bytes", "memory_total_bytes", "disk_used_bytes", "disk_total_bytes":
			if m.Type() != pmetric.MetricTypeGauge {
				return nil, errors.New("expected gauge")
			}
			points = m.Gauge().DataPoints()
		default:
			return nil, errors.New("unknown Box metric")
		}
		if points.Len() != 1 {
			return nil, errors.New("expected one reading")
		}
		p := points.At(0)
		ts := p.Timestamp().AsTime()
		if (!at.IsZero() && !ts.Equal(at)) || ts.After(now.Add(time.Minute)) || ts.Before(now.Add(-7*24*time.Hour)) {
			return nil, errors.New("invalid Box sample time")
		}
		at = ts
		if key == "cpu_percent" {
			v := p.DoubleValue()
			if p.ValueType() != pmetric.NumberDataPointValueTypeDouble || math.IsNaN(v) || v < 0 || v > 100 {
				return nil, errors.New("invalid CPU reading")
			}
			out[key] = v
		} else {
			if p.ValueType() != pmetric.NumberDataPointValueTypeInt || p.IntValue() < 0 {
				return nil, errors.New("invalid byte count")
			}
			out[key] = p.IntValue()
		}
	}
	out["timestamp"] = at.UTC().Format("2006-01-02 15:04:05.000")
	return out, nil
}

var transport = &http.Client{Timeout: 4 * time.Second, CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse }}

func post(req *http.Request, dest any) error {
	resp, err := transport.Do(req)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	if resp.StatusCode/100 != 2 {
		err := fmt.Errorf("Box metrics upstream returned %d", resp.StatusCode)
		if resp.StatusCode < 500 && resp.StatusCode != 429 {
			return consumererror.NewPermanent(err)
		}
		return err
	}
	if dest != nil {
		return json.NewDecoder(io.LimitReader(resp.Body, 65536)).Decode(dest)
	}
	_, err = io.Copy(io.Discard, resp.Body)
	return err
}

func (cfg *Config) store(ctx context.Context, md pmetric.Metrics, auth string) error {
	resources := md.ResourceMetrics()
	if resources.Len() == 0 || resources.Len() > 128 {
		return consumererror.NewPermanent(errors.New("invalid Box batch size"))
	}
	samples := make([]row, resources.Len())
	ids := make([]string, len(samples))
	now := time.Now()
	for i := range samples {
		r, err := decode(resources.At(i), now)
		if err != nil {
			return consumererror.NewPermanent(err)
		}
		samples[i] = r
		ids[i] = r["box_id"].(string)
	}
	body, err := json.Marshal(ids)
	if err != nil {
		return err
	}
	check, err := http.NewRequestWithContext(ctx, http.MethodPost, strings.TrimRight(cfg.API, "/")+"/runners/me/box-metric-owners", bytes.NewReader(body))
	if err != nil {
		return err
	}
	check.Header.Set("Authorization", auth)
	check.Header.Set("X-BoxLite-Source", "runner")
	check.Header.Set("Content-Type", "application/json")
	var owners map[string]string
	if err := post(check, &owners); err != nil {
		return err
	}
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	for i, r := range samples {
		if owners[ids[i]] == "" {
			continue
		}
		r["organization_id"] = owners[ids[i]]
		if err := enc.Encode(r); err != nil {
			return err
		}
	}
	if buf.Len() == 0 {
		return nil
	}
	insert, err := http.NewRequestWithContext(ctx, http.MethodPost, cfg.Endpoint, &buf)
	if err != nil {
		return err
	}
	insert.URL.RawQuery = url.Values{"query": {"INSERT INTO otel.box_metric FORMAT JSONEachRow"}, "wait_end_of_query": {"1"}, "async_insert": {"1"}, "wait_for_async_insert": {"1"}}.Encode()
	insert.Header.Set("Content-Type", "application/x-ndjson")
	insert.Header.Set("X-ClickHouse-User", cfg.Username)
	insert.Header.Set("X-ClickHouse-Key", cfg.Password)
	return post(insert, nil)
}
