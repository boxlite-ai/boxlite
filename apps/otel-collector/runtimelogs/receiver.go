// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package runtimelogs

import (
	"context"
	"errors"
	"net"
	"net/http"
	"time"

	"go.opentelemetry.io/collector/component"
	"go.opentelemetry.io/collector/consumer"
	"go.opentelemetry.io/collector/receiver"
	"go.uber.org/zap"
)

var typeStr = component.MustNewType("boxlite_runtime_logs")

// Config configures the OCB boxlite_runtime_logs receiver component.
type Config struct {
	Endpoint                 string        `mapstructure:"endpoint"`
	APIURL                   string        `mapstructure:"api_url"`
	APIKey                   string        `mapstructure:"api_key"`
	AuthCacheTTL             time.Duration `mapstructure:"auth_cache_ttl"`
	ClickHouseEndpoint       string        `mapstructure:"clickhouse_endpoint"`
	ClickHouseDatabase       string        `mapstructure:"clickhouse_database"`
	ClickHouseTable          string        `mapstructure:"clickhouse_table"`
	ClickHouseUsername       string        `mapstructure:"clickhouse_username"`
	ClickHousePassword       string        `mapstructure:"clickhouse_password"`
	MaxReplicas              int           `mapstructure:"max_replicas"`
	TotalBytesPerSec         float64       `mapstructure:"total_bytes_per_sec"`
	TotalRecordsPerSec       float64       `mapstructure:"total_records_per_sec"`
	FlushInterval            time.Duration `mapstructure:"flush_interval"`
	MaxBatchRows             int           `mapstructure:"max_batch_rows"`
	MaxBatchBytes            int           `mapstructure:"max_batch_bytes"`
	MaxCompressedBodyBytes   int64         `mapstructure:"max_compressed_body_bytes"`
	MaxDecompressedBodyBytes int64         `mapstructure:"max_decompressed_body_bytes"`
	MaxRecordsPerRequest     int           `mapstructure:"max_records_per_request"`
	MainTTLHours             int           `mapstructure:"main_ttl_hours"`
	ExecTTLHours             int           `mapstructure:"exec_ttl_hours"`
	CustomerQueueSize        int           `mapstructure:"customer_queue_size"`
	CustomerWorkers          int           `mapstructure:"customer_workers"`
}

func (c *Config) Validate() error {
	if c.Endpoint == "" {
		return errors.New("endpoint is required")
	}
	if c.APIURL == "" {
		return errors.New("api_url is required")
	}
	if c.ClickHouseEndpoint == "" {
		return errors.New("clickhouse_endpoint is required")
	}
	return nil
}

// NewFactory creates the OpenTelemetry Collector receiver factory for boxlite_runtime_logs.
func NewFactory() receiver.Factory {
	return receiver.NewFactory(
		typeStr,
		createDefaultConfig,
		receiver.WithLogs(createLogsReceiver, component.StabilityLevelAlpha),
	)
}

func createDefaultConfig() component.Config {
	return &Config{
		Endpoint:                 "0.0.0.0:4319",
		AuthCacheTTL:             45 * time.Second,
		ClickHouseDatabase:       "box_runtime",
		ClickHouseTable:          "box_logs",
		MaxReplicas:              2,
		TotalBytesPerSec:         10 * 1024 * 1024,
		TotalRecordsPerSec:       30_000,
		FlushInterval:            200 * time.Millisecond,
		MaxBatchRows:             5000,
		MaxBatchBytes:            2 * 1024 * 1024,
		MaxCompressedBodyBytes:   DefaultMaxCompressedBodyBytes,
		MaxDecompressedBodyBytes: DefaultMaxDecompressedBodyBytes,
		MaxRecordsPerRequest:     DefaultMaxRecordsPerRequest,
		MainTTLHours:             DefaultMainTTLHours,
		ExecTTLHours:             DefaultExecTTLHours,
		CustomerQueueSize:        256,
		CustomerWorkers:          4,
	}
}

type runtimeLogsReceiver struct {
	cfg       *Config
	logger    *zap.Logger
	writer    *ClickHouseWriter
	forwarder *CustomerOTLPForwarder
	server    *http.Server
}

func createLogsReceiver(
	_ context.Context,
	set receiver.Settings,
	cfg component.Config,
	_ consumer.Logs,
) (receiver.Logs, error) {
	c := cfg.(*Config)
	return &runtimeLogsReceiver{
		cfg:    c,
		logger: set.Logger,
	}, nil
}

func (r *runtimeLogsReceiver) Start(ctx context.Context, _ component.Host) error {
	writer, err := NewClickHouseWriter(ClickHouseWriterConfig{
		Endpoint:           r.cfg.ClickHouseEndpoint,
		Database:           r.cfg.ClickHouseDatabase,
		Table:              r.cfg.ClickHouseTable,
		Username:           r.cfg.ClickHouseUsername,
		Password:           r.cfg.ClickHousePassword,
		MaxReplicas:        r.cfg.MaxReplicas,
		TotalBytesPerSec:   r.cfg.TotalBytesPerSec,
		TotalRecordsPerSec: r.cfg.TotalRecordsPerSec,
		FlushInterval:      r.cfg.FlushInterval,
		MaxBatchRows:       r.cfg.MaxBatchRows,
		MaxBatchBytes:      r.cfg.MaxBatchBytes,
	})
	if err != nil {
		return err
	}
	writer.Start(ctx)
	r.writer = writer

	forwarder := NewCustomerOTLPForwarder(r.cfg.CustomerQueueSize, r.cfg.CustomerWorkers, nil, r.logger)
	forwarder.Start(ctx)
	r.forwarder = forwarder

	auth := NewAPIAuthorizer(r.cfg.APIURL, r.cfg.APIKey, r.cfg.AuthCacheTTL, nil)
	handler := NewIngestHandler(
		HandlerConfig{
			MaxCompressedBodyBytes:   r.cfg.MaxCompressedBodyBytes,
			MaxDecompressedBodyBytes: r.cfg.MaxDecompressedBodyBytes,
			MaxRecordsPerRequest:     r.cfg.MaxRecordsPerRequest,
			MainTTLHours:             r.cfg.MainTTLHours,
			ExecTTLHours:             r.cfg.ExecTTLHours,
		},
		auth,
		writer,
		forwarder,
		r.logger,
	)

	mux := http.NewServeMux()
	mux.Handle("/v1/logs", handler)
	mux.HandleFunc("/healthz", func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusOK)
	})

	ln, err := net.Listen("tcp", r.cfg.Endpoint)
	if err != nil {
		forwarder.Shutdown()
		writer.Shutdown(ctx)
		return err
	}

	r.server = &http.Server{
		Handler:           mux,
		ReadHeaderTimeout: 10 * time.Second,
	}
	go func() {
		if err := r.server.Serve(ln); err != nil && !errors.Is(err, http.ErrServerClosed) {
			r.logger.Error("runtime logs HTTP server failed", zap.Error(err))
		}
	}()
	return nil
}

func (r *runtimeLogsReceiver) Shutdown(ctx context.Context) error {
	if r.server != nil {
		_ = r.server.Shutdown(ctx)
	}
	if r.writer != nil {
		r.writer.Shutdown(ctx)
	}
	if r.forwarder != nil {
		r.forwarder.Shutdown()
	}
	return nil
}
