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
	"regexp"
	"strings"
	"time"

	"go.opentelemetry.io/collector/client"
	"go.opentelemetry.io/collector/component"
	"go.opentelemetry.io/collector/consumer"
	"go.opentelemetry.io/collector/consumer/consumererror"
	"go.opentelemetry.io/collector/pdata/pmetric"
	"go.opentelemetry.io/collector/processor"
	"go.uber.org/zap"
)

var validDatabaseName = regexp.MustCompile(`^[A-Za-z_][A-Za-z0-9_]*$`)

type Config struct {
	API      string `mapstructure:"api_url"`
	Endpoint string `mapstructure:"endpoint"`
	Database string `mapstructure:"database"`
	Username string `mapstructure:"username"`
	Password string `mapstructure:"password"`
}

func NewFactory() processor.Factory {
	return processor.NewFactory(component.MustNewType("boxmetric"), func() component.Config { return &Config{Database: "otel"} },
		processor.WithMetrics(create, component.StabilityLevelAlpha))
}

type router struct {
	component.StartFunc
	component.ShutdownFunc
	consumer.Metrics
}

func create(_ context.Context, set processor.Settings, raw component.Config, next consumer.Metrics) (processor.Metrics, error) {
	cfg := raw.(*Config)
	db := cfg.Database
	if db == "" {
		db = "otel"
	}
	if !validDatabaseName.MatchString(db) {
		return nil, fmt.Errorf("invalid ClickHouse database name %q", db)
	}
	logger := set.Logger
	if logger == nil {
		logger = zap.NewNop()
	}
	h := &handler{cfg: cfg, db: db, logger: logger}
	route, err := consumer.NewMetrics(func(ctx context.Context, md pmetric.Metrics) error {
		meta := client.FromContext(ctx).Metadata
		marker := meta.Get("x-boxlite-metrics")
		if len(marker) == 0 {
			return next.ConsumeMetrics(ctx, md)
		}
		auth := meta.Get("authorization")
		if len(marker) != 1 || marker[0] != "v1" || len(auth) != 1 || !strings.HasPrefix(auth[0], "Bearer ") {
			logger.Warn("Rejected Box metrics batch with invalid Runner credentials")
			return consumererror.NewPermanent(errors.New("invalid Runner credentials"))
		}
		return h.store(ctx, md, auth[0])
	})
	return &router{Metrics: route}, err
}

type handler struct {
	cfg    *Config
	db     string
	logger *zap.Logger
}

type row map[string]any

type decodedSample struct {
	boxID string
	at    time.Time
	row   row
}

type boxOwner struct {
	OrganizationID string `json:"organizationId"`
	AssignedAtMs   int64  `json:"assignedAtMs"`
}

func decode(r pmetric.ResourceMetrics, now time.Time) (decodedSample, error) {
	id, ok := r.Resource().Attributes().Get("box.id")
	if !ok || id.Str() == "" || len(id.Str()) > 128 || r.ScopeMetrics().Len() != 1 {
		return decodedSample{}, errors.New("invalid Box resource")
	}
	scope := r.ScopeMetrics().At(0)
	ms := scope.Metrics()
	if scope.Scope().Name() != "boxlite.runner.box_metric.v1" || ms.Len() < 1 || ms.Len() > 7 {
		return decodedSample{}, errors.New("invalid Box scope")
	}
	out := row{"box_id": id.Str()}
	var at time.Time
	for i := 0; i < ms.Len(); i++ {
		m := ms.At(i)
		key := m.Name()
		if _, exists := out[key]; exists {
			return decodedSample{}, errors.New("duplicate Box metric")
		}
		var points pmetric.NumberDataPointSlice
		switch key {
		case "network_bytes_sent", "network_bytes_received":
			if m.Type() != pmetric.MetricTypeSum || !m.Sum().IsMonotonic() || m.Sum().AggregationTemporality() != pmetric.AggregationTemporalityCumulative {
				return decodedSample{}, errors.New("expected cumulative counter")
			}
			points = m.Sum().DataPoints()
		case "cpu_percent", "memory_bytes", "memory_total_bytes", "disk_used_bytes", "disk_total_bytes":
			if m.Type() != pmetric.MetricTypeGauge {
				return decodedSample{}, errors.New("expected gauge")
			}
			points = m.Gauge().DataPoints()
		default:
			return decodedSample{}, errors.New("unknown Box metric")
		}
		if points.Len() != 1 {
			return decodedSample{}, errors.New("expected one reading")
		}
		p := points.At(0)
		ts := p.Timestamp().AsTime()
		if (!at.IsZero() && !ts.Equal(at)) || ts.After(now.Add(time.Minute)) || ts.Before(now.Add(-7*24*time.Hour)) {
			return decodedSample{}, errors.New("invalid Box sample time")
		}
		at = ts
		if key == "cpu_percent" {
			v := p.DoubleValue()
			if p.ValueType() != pmetric.NumberDataPointValueTypeDouble || math.IsNaN(v) || math.IsInf(v, 0) || v < 0 || v > 100 {
				return decodedSample{}, errors.New("invalid CPU reading")
			}
			out[key] = v
		} else {
			if p.ValueType() != pmetric.NumberDataPointValueTypeInt || p.IntValue() < 0 {
				return decodedSample{}, errors.New("invalid byte count")
			}
			out[key] = p.IntValue()
		}
	}
	out["timestamp"] = at.UTC().Format("2006-01-02 15:04:05.000")
	return decodedSample{boxID: id.Str(), at: at, row: out}, nil
}

// Keep each upstream hop well below the Runner's 12s delivery timeout.
var transport = &http.Client{Timeout: 3500 * time.Millisecond, CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse }}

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

func (h *handler) store(ctx context.Context, md pmetric.Metrics, auth string) error {
	resources := md.ResourceMetrics()
	if resources.Len() == 0 || resources.Len() > 128 {
		h.logger.Warn("Rejected Box metrics batch with invalid size", zap.Int("size", resources.Len()))
		return consumererror.NewPermanent(errors.New("invalid Box batch size"))
	}
	samples := make([]decodedSample, 0, resources.Len())
	ids := make([]string, 0, resources.Len())
	now := time.Now()
	droppedInvalid := 0
	var lastDecodeErr error
	for i := 0; i < resources.Len(); i++ {
		s, err := decode(resources.At(i), now)
		if err != nil {
			droppedInvalid++
			lastDecodeErr = err
			continue
		}
		samples = append(samples, s)
		ids = append(ids, s.boxID)
	}
	if droppedInvalid > 0 {
		h.logger.Warn("Dropped invalid Box metrics samples",
			zap.Int("dropped", droppedInvalid),
			zap.Int("accepted", len(samples)),
			zap.Error(lastDecodeErr),
		)
	}
	if len(samples) == 0 {
		return consumererror.NewPermanent(fmt.Errorf("no valid Box samples in batch: %w", lastDecodeErr))
	}
	body, err := json.Marshal(ids)
	if err != nil {
		return err
	}
	check, err := http.NewRequestWithContext(ctx, http.MethodPost, strings.TrimRight(h.cfg.API, "/")+"/runners/me/box-metric-owners", bytes.NewReader(body))
	if err != nil {
		return err
	}
	check.Header.Set("Authorization", auth)
	check.Header.Set("X-BoxLite-Source", "runner")
	check.Header.Set("Content-Type", "application/json")
	var owners map[string]boxOwner
	if err := post(check, &owners); err != nil {
		h.logger.Warn("Box metrics ownership lookup failed", zap.Error(err))
		return err
	}
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	droppedUnowned := 0
	droppedPreAssigned := 0
	for _, s := range samples {
		owner, ok := owners[s.boxID]
		if !ok || owner.OrganizationID == "" {
			droppedUnowned++
			continue
		}
		if owner.AssignedAtMs > 0 && s.at.UnixMilli() < owner.AssignedAtMs {
			droppedPreAssigned++
			continue
		}
		s.row["organization_id"] = owner.OrganizationID
		if err := enc.Encode(s.row); err != nil {
			return err
		}
	}
	if droppedPreAssigned > 0 {
		h.logger.Warn("Dropped pre-assignment Box metrics samples", zap.Int("dropped", droppedPreAssigned))
	}
	if droppedUnowned > 0 {
		h.logger.Debug("Skipped Box metrics samples without active owner", zap.Int("skipped", droppedUnowned))
	}
	if buf.Len() == 0 {
		return nil
	}
	insert, err := http.NewRequestWithContext(ctx, http.MethodPost, h.cfg.Endpoint, &buf)
	if err != nil {
		return err
	}
	insert.URL.RawQuery = url.Values{
		"query":                 {fmt.Sprintf("INSERT INTO %s.box_metric FORMAT JSONEachRow", h.db)},
		"wait_end_of_query":     {"1"},
		"async_insert":          {"1"},
		"wait_for_async_insert": {"1"},
	}.Encode()
	insert.Header.Set("Content-Type", "application/x-ndjson")
	insert.Header.Set("X-ClickHouse-User", h.cfg.Username)
	insert.Header.Set("X-ClickHouse-Key", h.cfg.Password)
	if err := post(insert, nil); err != nil {
		h.logger.Warn("Box metrics ClickHouse insert failed", zap.Error(err))
		return err
	}
	return nil
}
