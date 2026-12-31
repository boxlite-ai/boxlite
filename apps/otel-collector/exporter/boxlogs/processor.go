// SPDX-License-Identifier: AGPL-3.0-only

// Package boxlogs terminates Runner runtime-log batches before customer telemetry fan-out.
package boxlogs

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"regexp"
	"strings"
	"time"

	"go.opentelemetry.io/collector/client"
	"go.opentelemetry.io/collector/component"
	"go.opentelemetry.io/collector/consumer"
	"go.opentelemetry.io/collector/consumer/consumererror"
	"go.opentelemetry.io/collector/pdata/plog"
	"go.opentelemetry.io/collector/processor"
	"go.uber.org/zap"
)

const (
	HeaderMarker = "x-boxlite-logs"

	attrBoxID          = "box.id"
	attrLogSource      = "box.log.source"
	attrLogStream      = "box.log.stream"
	attrLogExecutionID = "box.log.execution_id"

	maxBoxesPerBatch     = 128
	maxRecordsPerBatch   = 2048
	maxExecutionIDBytes  = 128
	maxBodyBytes         = 32*1024 + len("...[truncated]")
	maxBatchPayloadBytes = 4 * 1024 * 1024
	maxTimestampPast     = 3 * 24 * time.Hour
	maxTimestampFuture   = 1 * time.Minute
)

var validSQLIdent = regexp.MustCompile(`^[A-Za-z_][A-Za-z0-9_]*$`)

// Config configures the boxlogs OTel Collector processor.
type Config struct {
	APIURL   string `mapstructure:"api_url"`
	Endpoint string `mapstructure:"endpoint"`
	Database string `mapstructure:"database"`
	Table    string `mapstructure:"table"`
	Username string `mapstructure:"username"`
	Password string `mapstructure:"password"`
}

func defaultConfig() component.Config {
	return &Config{Database: "otel", Table: "box_log"}
}

// NewFactory returns the OTel Collector processor factory for boxlogs.
func NewFactory() processor.Factory {
	return processor.NewFactory(
		component.MustNewType("boxlogs"),
		defaultConfig,
		processor.WithLogs(create, component.StabilityLevelAlpha),
	)
}

type router struct {
	component.StartFunc
	component.ShutdownFunc
	consumer.Logs
}

func create(ctx context.Context, set processor.Settings, raw component.Config, next consumer.Logs) (processor.Logs, error) {
	return createWithClient(ctx, set, raw, next, nil)
}

func createWithClient(_ context.Context, set processor.Settings, raw component.Config, next consumer.Logs, httpClient *http.Client) (processor.Logs, error) {
	cfg := *raw.(*Config)
	if cfg.Database == "" {
		cfg.Database = "otel"
	}
	if cfg.Table == "" {
		cfg.Table = "box_log"
	}
	if !validSQLIdent.MatchString(cfg.Database) {
		return nil, fmt.Errorf("invalid ClickHouse database name %q", cfg.Database)
	}
	if !validSQLIdent.MatchString(cfg.Table) {
		return nil, fmt.Errorf("invalid ClickHouse table name %q", cfg.Table)
	}
	logger := set.Logger
	if logger == nil {
		logger = zap.NewNop()
	}
	if httpClient == nil {
		httpClient = &http.Client{
			Timeout: 5 * time.Second,
			CheckRedirect: func(*http.Request, []*http.Request) error {
				return http.ErrUseLastResponse
			},
		}
	}
	h := &handler{cfg: cfg, logger: logger, client: httpClient}
	route, err := consumer.NewLogs(func(ctx context.Context, ld plog.Logs) error {
		meta := client.FromContext(ctx).Metadata
		marker := meta.Get(HeaderMarker)
		if len(marker) == 0 {
			return next.ConsumeLogs(ctx, ld)
		}
		auth := meta.Get("authorization")
		if len(marker) != 1 || marker[0] != "v1" || len(auth) != 1 ||
			!strings.HasPrefix(auth[0], "Bearer ") || strings.TrimSpace(strings.TrimPrefix(auth[0], "Bearer ")) == "" {
			logger.Warn("Rejected Box runtime logs batch with invalid Runner credentials")
			return consumererror.NewPermanent(errors.New("invalid Runner credentials"))
		}
		return h.store(ctx, ld, auth[0])
	})
	return &router{Logs: route}, err
}

type handler struct {
	cfg    Config
	logger *zap.Logger
	client *http.Client
}

type boxOwner struct {
	OrganizationID string `json:"organizationId"`
}

type clickHouseRow struct {
	OrganizationID string `json:"organization_id"`
	BoxID          string `json:"box_id"`
	Timestamp      string `json:"timestamp"`
	Source         string `json:"source"`
	Stream         string `json:"stream"`
	ExecutionID    string `json:"execution_id"`
	Body           string `json:"body"`
}

func (h *handler) post(req *http.Request, dest any) error {
	resp, err := h.client.Do(req)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		_, _ = io.Copy(io.Discard, io.LimitReader(resp.Body, 4096))
		err := fmt.Errorf("box logs upstream returned %d", resp.StatusCode)
		if resp.StatusCode < 500 && resp.StatusCode != http.StatusTooManyRequests {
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

func (h *handler) store(ctx context.Context, ld plog.Logs, auth string) error {
	rls := ld.ResourceLogs()
	totalRecords := ld.LogRecordCount()
	if rls.Len() == 0 || rls.Len() > maxBoxesPerBatch || totalRecords == 0 || totalRecords > maxRecordsPerBatch {
		return consumererror.NewPermanent(errors.New("invalid Box logs batch size"))
	}

	now := time.Now().UTC()
	minTS := now.Add(-maxTimestampPast)
	maxTS := now.Add(maxTimestampFuture)
	rows := make([]clickHouseRow, 0, totalRecords)
	seenIDs := make(map[string]struct{}, rls.Len())
	ids := make([]string, 0, rls.Len())
	totalPayloadBytes := 0
	droppedInvalid := 0

	for i := 0; i < rls.Len(); i++ {
		rl := rls.At(i)
		idVal, ok := rl.Resource().Attributes().Get(attrBoxID)
		if !ok {
			droppedInvalid++
			continue
		}
		boxID := idVal.AsString()
		if boxID == "" || len(boxID) > 128 {
			droppedInvalid++
			continue
		}
		sls := rl.ScopeLogs()
		for j := 0; j < sls.Len(); j++ {
			recs := sls.At(j).LogRecords()
			for k := 0; k < recs.Len(); k++ {
				rec := recs.At(k)
				ra := rec.Attributes()
				srcVal, ok := ra.Get(attrLogSource)
				if !ok {
					droppedInvalid++
					continue
				}
				source := srcVal.AsString()
				if source != "main" && source != "exec" {
					droppedInvalid++
					continue
				}
				strVal, ok := ra.Get(attrLogStream)
				if !ok {
					droppedInvalid++
					continue
				}
				stream := strVal.AsString()
				if stream != "stdout" && stream != "stderr" {
					droppedInvalid++
					continue
				}
				executionID := ""
				if execVal, ok := ra.Get(attrLogExecutionID); ok {
					executionID = execVal.AsString()
				}
				if len(executionID) > maxExecutionIDBytes {
					droppedInvalid++
					continue
				}
				bodyText := rec.Body().AsString()
				if len(bodyText) > maxBodyBytes {
					droppedInvalid++
					continue
				}
				ts := rec.Timestamp().AsTime().UTC()
				if rec.Timestamp() == 0 {
					ts = now
				} else if ts.Before(minTS) || ts.After(maxTS) {
					droppedInvalid++
					continue
				}
				totalPayloadBytes += len(boxID) + len(executionID) + len(bodyText)
				if totalPayloadBytes > maxBatchPayloadBytes {
					return consumererror.NewPermanent(errors.New("Box logs batch exceeds max payload bytes"))
				}
				if _, exists := seenIDs[boxID]; !exists {
					seenIDs[boxID] = struct{}{}
					ids = append(ids, boxID)
				}
				rows = append(rows, clickHouseRow{
					BoxID:       boxID,
					Timestamp:   ts.Format("2006-01-02 15:04:05.000000000"),
					Source:      source,
					Stream:      stream,
					ExecutionID: executionID,
					Body:        bodyText,
				})
			}
		}
	}
	if droppedInvalid > 0 {
		h.logger.Warn("Dropped invalid Box runtime log records",
			zap.Int("dropped", droppedInvalid),
			zap.Int("accepted", len(rows)),
		)
	}
	if len(rows) == 0 {
		return consumererror.NewPermanent(errors.New("no valid Box log records in batch"))
	}

	body, err := json.Marshal(ids)
	if err != nil {
		return err
	}
	check, err := http.NewRequestWithContext(ctx, http.MethodPost, strings.TrimRight(h.cfg.APIURL, "/")+"/runners/me/box-log-owners", bytes.NewReader(body))
	if err != nil {
		return err
	}
	check.Header.Set("Authorization", auth)
	check.Header.Set("X-BoxLite-Source", "runner")
	check.Header.Set("Content-Type", "application/json")
	var owners map[string]boxOwner
	if err := h.post(check, &owners); err != nil {
		h.logger.Warn("Box logs ownership lookup failed", zap.Error(err))
		return err
	}

	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	enc.SetEscapeHTML(false)
	for i := range rows {
		owner, ok := owners[rows[i].BoxID]
		if !ok || owner.OrganizationID == "" {
			continue
		}
		rows[i].OrganizationID = owner.OrganizationID
		if err := enc.Encode(&rows[i]); err != nil {
			return err
		}
	}
	if buf.Len() == 0 {
		return nil
	}

	insert, err := http.NewRequestWithContext(ctx, http.MethodPost, h.cfg.Endpoint, &buf)
	if err != nil {
		return err
	}
	insert.URL.RawQuery = url.Values{
		"query":                 {fmt.Sprintf("INSERT INTO %s.%s FORMAT JSONEachRow", h.cfg.Database, h.cfg.Table)},
		"wait_end_of_query":     {"1"},
		"async_insert":          {"1"},
		"wait_for_async_insert": {"1"},
	}.Encode()
	insert.Header.Set("Content-Type", "application/x-ndjson")
	insert.Header.Set("X-ClickHouse-User", h.cfg.Username)
	insert.Header.Set("X-ClickHouse-Key", h.cfg.Password)
	if err := h.post(insert, nil); err != nil {
		h.logger.Warn("Box logs ClickHouse insert failed", zap.Error(err))
		return err
	}
	return nil
}
