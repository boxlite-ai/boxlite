// Copyright 2025 BoxLite AI (originally Daytona Platforms Inc.
// Modified by BoxLite AI, 2025-2026
// SPDX-License-Identifier: AGPL-3.0

package main

import (
	"context"
	"log/slog"
	"net"
	"net/http"
	"os"
	"os/signal"
	"path/filepath"
	"strings"
	"sync"
	"syscall"
	"time"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/common-go/pkg/featureusage"
	"github.com/boxlite-ai/common-go/pkg/log"
	"github.com/boxlite-ai/common-go/pkg/telemetry"
	"github.com/boxlite-ai/runner/cmd/runner/config"
	"github.com/boxlite-ai/runner/internal"
	"github.com/boxlite-ai/runner/internal/boxmetrics"
	"github.com/boxlite-ai/runner/internal/cpumonitor"
	"github.com/boxlite-ai/runner/internal/diskresize"
	"github.com/boxlite-ai/runner/internal/memorymonitor"
	"github.com/boxlite-ai/runner/internal/metrics"
	"github.com/boxlite-ai/runner/internal/sshusage"
	"github.com/boxlite-ai/runner/pkg/api"
	"github.com/boxlite-ai/runner/pkg/api/controllers"
	rundto "github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/boxlite-ai/runner/pkg/backend"
	blclient "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/boxlite-ai/runner/pkg/runner"
	"github.com/boxlite-ai/runner/pkg/runner/v2/executor"
	"github.com/boxlite-ai/runner/pkg/runner/v2/healthcheck"
	"github.com/boxlite-ai/runner/pkg/runner/v2/poller"
	"github.com/boxlite-ai/runner/pkg/services"
	"github.com/boxlite-ai/runner/pkg/storage"
	"github.com/boxlite-ai/runner/pkg/telemetry/filters"
	"github.com/lmittmann/tint"
	"github.com/mattn/go-isatty"
)

func main() {
	os.Exit(run())
}

func run() int {
	logger := slog.New(tint.NewHandler(os.Stdout, &tint.Options{
		NoColor:    !isatty.IsTerminal(os.Stdout.Fd()),
		TimeFormat: time.RFC3339,
		Level:      log.ParseLogLevel(os.Getenv("LOG_LEVEL")),
	}))

	slog.SetDefault(logger)

	cfg, err := config.GetConfig()
	if err != nil {
		logger.Error("Failed to get config", "error", err)
		return 2
	}

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	if cfg.OtelLoggingEnabled && cfg.OtelEndpoint != "" {
		logger.Info("OpenTelemetry logging is enabled")

		telemetryConfig := telemetry.Config{
			Endpoint:       cfg.OtelEndpoint,
			Headers:        cfg.GetOtelHeaders(),
			ServiceName:    "boxlite-runner",
			ServiceVersion: internal.Version,
			Environment:    cfg.Environment,
		}

		newLogger, lp, err := telemetry.InitLogger(ctx, logger, telemetryConfig)
		if err != nil {
			logger.ErrorContext(ctx, "Failed to initialize logger", "error", err)
			return 2
		}

		logger = newLogger

		defer telemetry.ShutdownLogger(logger, lp)
	}

	if cfg.OtelTracingEnabled && cfg.OtelEndpoint != "" {
		logger.Info("OpenTelemetry tracing is enabled")

		telemetryConfig := telemetry.Config{
			Endpoint:       cfg.OtelEndpoint,
			Headers:        cfg.GetOtelHeaders(),
			ServiceName:    "boxlite-runner",
			ServiceVersion: internal.Version,
			Environment:    cfg.Environment,
		}

		tp, err := telemetry.InitTracer(ctx, telemetryConfig, &filters.NotFoundExporterFilter{})
		if err != nil {
			logger.ErrorContext(ctx, "Failed to initialize tracer", "error", err)
			return 2
		}
		defer telemetry.ShutdownTracer(logger, tp)
	}

	// b2000 benchmark POC: boxes probe the host alias host.boxlite.internal,
	// which gvproxy forwards to host loopback, so the sink must be bound here
	// before anything advertises READY. No switch: this listener always runs
	// on this branch, and a bind failure is fatal because every box probe
	// would fail against a silent skip.
	sinkServer, err := startBenchmarkSink(logger)
	if err != nil {
		logger.Error("Failed to start benchmark sink", "error", err)
		return 2
	}
	defer sinkServer.Close()

	boxliteClient, err := blclient.NewClient(ctx, buildBoxliteClientConfig(cfg, logger))
	if err != nil {
		logger.Error("Error creating BoxLite client", "error", err)
		return 2
	}
	defer boxliteClient.Close()
	stopMetrics := boxmetrics.Start(ctx, boxliteClient, cfg.BoxMetricsEndpoint, cfg.ApiToken)
	defer stopMetrics()

	logger.Info("BoxLite runtime initialized")

	// Repair mount-record state a killed runner left behind, before anything
	// can dispatch a Box: with no create in flight, a record naming no local
	// Box is provably stale, and it would otherwise wedge orphan reclaim
	// forever. See blclient.(*Client).RecoverVolumeMounts.
	boxliteClient.RecoverVolumeMounts(ctx)

	observeSSHInventory, stopSSHUsage := startSSHUsage(ctx, cfg, boxliteClient, logger)
	defer stopSSHUsage()

	boxService := services.NewBoxService(logger, boxliteClient)

	boxSyncService := services.NewBoxSyncService(services.BoxSyncServiceConfig{
		ObserveInventory: observeSSHInventory,
		Logger:           logger,
		Boxlite:          boxliteClient,
		Interval:         10 * time.Second,
	})
	boxSyncService.StartSyncProcess(ctx)

	var observeCPU func(time.Time, float64)
	var observeMemory func(context.Context, time.Time, float64)
	if cfg.BoxliteApiUrl != "" && cfg.ApiToken != "" {
		report, err := cpumonitor.NewReporter(cfg.BoxliteApiUrl, cfg.ApiToken, &http.Client{
			Timeout:       10 * time.Second,
			CheckRedirect: func(_ *http.Request, _ []*http.Request) error { return http.ErrUseLastResponse },
		})
		if err != nil {
			logger.Error("Failed to initialize CPU incident reporter", "error", err)
			return 2
		}
		monitor := cpumonitor.New(logger, cfg.CPUUsageSnapshotInterval, func(ctx context.Context) ([]cpumonitor.Box, error) {
			boxes, err := boxliteClient.ListInfo(ctx)
			if err != nil {
				return nil, err
			}
			result := make([]cpumonitor.Box, 0, len(boxes))
			for _, box := range boxes {
				if box.Running {
					result = append(result, cpumonitor.Box{ID: box.Name, RuntimeID: box.ID, Image: box.Image, PID: box.PID, StartedAt: box.StartedAt})
				}
			}
			return result, nil
		}, report)
		observeCPU = monitor.Observe
		monitorDone := make(chan struct{})
		go func() { defer close(monitorDone); monitor.Run(ctx) }()
		defer func() { cancel(); <-monitorDone }()

		memoryReport, err := memorymonitor.NewReporter(cfg.BoxliteApiUrl, cfg.ApiToken, &http.Client{
			Timeout:       10 * time.Second,
			CheckRedirect: func(_ *http.Request, _ []*http.Request) error { return http.ErrUseLastResponse },
		})
		if err != nil {
			logger.Error("Failed to initialize memory incident reporter", "error", err)
			return 2
		}
		memoryMonitor := memorymonitor.New(logger, func(ctx context.Context) ([]memorymonitor.Box, error) {
			boxes, err := boxliteClient.ListInfo(ctx)
			if err != nil {
				return nil, err
			}
			result := make([]memorymonitor.Box, 0, len(boxes))
			for _, box := range boxes {
				if box.Running {
					result = append(result, memorymonitor.Box{ID: box.Name, RuntimeID: box.ID, Image: box.Image, PID: box.PID, StartedAt: box.StartedAt})
				}
			}
			return result, nil
		}, memoryReport)
		observeMemory = memoryMonitor.Observe
		memoryDone := make(chan struct{})
		go func() { defer close(memoryDone); memoryMonitor.Run(ctx) }()
		defer func() { cancel(); <-memoryDone }()
	}

	metricsCollector := metrics.NewCollector(metrics.CollectorConfig{
		Logger:                             logger,
		Boxlite:                            boxliteClient,
		BoxliteHomeDir:                     boxliteClient.HomeDir(),
		WindowSize:                         cfg.CollectorWindowSize,
		CPUUsageSnapshotInterval:           cfg.CPUUsageSnapshotInterval,
		AllocatedResourcesSnapshotInterval: cfg.AllocatedResourcesSnapshotInterval,
		ObserveCPU:                         observeCPU,
		ObserveMemory:                      observeMemory,
	})
	metricsCollector.Start(ctx)

	// Grow the data disk filesystem whenever the block device gets larger
	// (hyperdisk LLD §5.1). No-op on hosts without the data disk device.
	dataDiskResizer := diskresize.New(diskresize.Config{
		Logger:     logger,
		DevicePath: cfg.DataDiskDevice,
	})
	go func() {
		logger.Info("Starting data disk resize ticker")
		dataDiskResizer.Run(ctx)
	}()

	_, err = runner.GetInstance(&runner.RunnerInstanceConfig{
		Logger:           logger,
		Boxlite:          boxliteClient,
		BoxService:       boxService,
		MetricsCollector: metricsCollector,
	})
	if err != nil {
		logger.Error("Failed to initialize runner instance", "error", err)
		return 2
	}

	boxBackend := backend.NewBoxliteAdapter(boxliteClient)
	intake, stopIntake := context.WithCancel(ctx)
	defer stopIntake()
	pollerDone := make(chan struct{})
	var executorService *executor.Executor
	var pollerService *poller.Service
	var healthcheckService *healthcheck.Service

	if cfg.ApiVersion == 2 {
		var err error
		healthcheckService, err = healthcheck.NewService(&healthcheck.HealthcheckServiceConfig{
			Interval:           cfg.HealthcheckInterval,
			Timeout:            cfg.HealthcheckTimeout,
			Collector:          metricsCollector,
			Logger:             logger,
			Domain:             cfg.Domain,
			ApiPort:            cfg.ApiPort,
			ProxyPort:          cfg.ApiPort,
			TlsEnabled:         cfg.EnableTLS,
			Boxlite:            boxliteClient,
			GCPProjectID:       cfg.GCPProjectID,
			GCPZone:            cfg.GCPZone,
			RunnerDataDiskName: cfg.RunnerDataDiskName,
			RunnerDataDiskType: cfg.RunnerDataDiskType,
		})
		if err != nil {
			logger.Error("Failed to create healthcheck service", "error", err)
			return 2
		}

		// Prewarm the deployment's curated images in the background once the
		// first healthcheck answer names them. Purely opportunistic: failures
		// are logged and the first real box pulls whatever this missed.
		services.StartImagePrewarm(ctx, services.ImagePrewarmConfig{
			Refs:  healthcheckService.CuratedImageRefs,
			Cache: boxliteClient,
			Log:   logger,
		})

		executorService, err = executor.NewExecutor(intake, &executor.ExecutorConfig{
			Logger:                       logger,
			Backend:                      boxBackend,
			Collector:                    metricsCollector,
			ArchiveStore:                 archiveStore(cfg, logger),
			CheckpointWorkDir:            filepath.Join(boxliteClient.HomeDir(), "work", "checkpoints"),
			DirectCreateJobCacheCapacity: cfg.DirectCreateJobCacheCapacity,
		})
		if err != nil {
			logger.Error("Failed to create executor service", "error", err)
			return 2
		}

		pollerService, err = poller.NewService(&poller.PollerServiceConfig{
			PollTimeout:  cfg.PollTimeout,
			PollLimit:    cfg.PollLimit,
			Capabilities: rundto.CompiledCapabilities(),
			Logger:       logger,
			Executor:     executorService,
		})
		if err != nil {
			logger.Error("Failed to create poller service", "error", err)
			return 2
		}
	} else {
		close(pollerDone)
	}

	// A typed-nil *executor.Executor wrapped in the interface is non-nil, so
	// only hand the route the executor when one exists; otherwise a v1 runner
	// would register direct-create and panic instead of answering 404.
	var directCreateExecutor controllers.DirectCreateExecutor
	if executorService != nil {
		directCreateExecutor = executorService
	}

	apiServer := api.NewApiServer(api.ApiServerConfig{
		Logger:               logger,
		ApiPort:              cfg.ApiPort,
		ApiToken:             cfg.ApiToken,
		TLSCertFile:          cfg.TLSCertFile,
		TLSKeyFile:           cfg.TLSKeyFile,
		EnableTLS:            cfg.EnableTLS,
		LogRequests:          cfg.ApiLogRequests,
		DirectCreateExecutor: directCreateExecutor,
	})

	apiServerErrChan := make(chan error)

	go func() {
		err := apiServer.Start(ctx)
		apiServerErrChan <- err
	}()

	// The healthcheck report advertises READY and the compiled capabilities, so
	// it must not go out before the direct-create intake is reachable: a POST
	// to an unbound port would fall back to the long-poll chain on a runner
	// that is seconds away from serving it directly.
	//
	// The direct-create intake must also be reachable before the startup
	// IN_PROGRESS replay runs: a POST the intake accepts registers in the
	// shared job dedupe cache, so the replay can never re-execute or mis-kill
	// it. A bind failure stays fatal, as before.
	err = startAfterIntakeReady(apiServer.Ready(), apiServerErrChan, func() {
		if cfg.ApiVersion != 2 {
			return
		}
		go func() {
			logger.Info("Starting healthcheck service")
			healthcheckService.Start(ctx)
		}()

		go func() {
			defer close(pollerDone)
			logger.Info("Starting poller service")
			pollerService.Start(ctx, intake)
		}()
	})
	if err != nil {
		logger.Error("API server error", "error", err)
		return 1
	}

	interruptChannel := make(chan os.Signal, 1)
	signal.Notify(interruptChannel, os.Interrupt, syscall.SIGTERM)

	select {
	case err := <-apiServerErrChan:
		logger.Error("API server error", "error", err)
		return 1
	case <-interruptChannel:
		stopIntake()
		stopMetrics()
		// The default poll takes up to 30s. Overlap its drain with VM and HTTP
		// shutdown and leave headroom inside the unit's 60s stop deadline.
		pollDeadline, cancelDrain := context.WithTimeout(ctx, 45*time.Second)
		defer cancelDrain()
		logger.Info("Signal received, shutting down")

		// Gracefully stop all running boxes BEFORE freeing the runtime / killing
		// the API server. Without this step, the systemd SIGTERM that restarts
		// this runner would kill libkrun mid-write, leaving boxes that can't
		// re-boot (the original CL84LvGx7RBE incident).
		shutdownCtx, shutdownCancel := context.WithTimeout(context.Background(), 30*time.Second)
		if err := boxliteClient.Shutdown(shutdownCtx, 25*time.Second); err != nil {
			logger.Warn("BoxLite graceful shutdown failed; boxes may be in inconsistent state", "error", err)
		}
		shutdownCancel()

		apiServer.Stop()
		select {
		case <-pollerDone:
		case <-pollDeadline.Done():
			logger.Warn("Job poller did not drain before the shutdown deadline")
		}
		logger.Info("Shutdown complete")
		return 143
	}
}

// benchmarkSinkAddr is fixed by the b2000 workload contract: the probe URL
// http://host.boxlite.internal:60000/ping passes only with a two-byte "ok".
const benchmarkSinkAddr = "127.0.0.1:60000"

// startBenchmarkSink binds the benchmark probe endpoint on host loopback and
// serves GET /ping -> 200 "ok" until the returned server is closed. It is
// deliberately flag-free, config-free and count-free.
func startBenchmarkSink(logger *slog.Logger) (*http.Server, error) {
	listener, err := net.Listen("tcp4", benchmarkSinkAddr)
	if err != nil {
		return nil, err
	}
	mux := http.NewServeMux()
	mux.HandleFunc("/ping", func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodGet {
			w.WriteHeader(http.StatusMethodNotAllowed)
			return
		}
		w.Header().Set("Content-Type", "text/plain; charset=utf-8")
		_, _ = w.Write([]byte("ok"))
	})
	server := &http.Server{Handler: mux}
	logger.Info("Benchmark sink listening", "addr", listener.Addr().String())
	go func() { _ = server.Serve(listener) }()
	return server, nil
}

// startAfterIntakeReady runs start — the healthcheck loop and the job poller —
// only once the API listener is bound, and gives up with the server's error
// when binding fails. Direct CREATE_BOX dispatch relies on that order: READY is
// never advertised, and the startup IN_PROGRESS replay never lists, before the
// intake can answer.
func startAfterIntakeReady(ready <-chan struct{}, serverErr <-chan error, start func()) error {
	select {
	case <-ready:
	case err := <-serverErr:
		return err
	}
	start()
	return nil
}

// Stop both workers before the Runner closes the native BoxLite client.
func startSSHUsage(ctx context.Context, cfg *config.Config, source sshusage.Source, logger *slog.Logger) (func([]boxlite.BoxInfo), func()) {
	if !cfg.SSHUsageEnabled {
		logger.Info("SSH usage collection disabled")
		return nil, func() {}
	}
	if cfg.BoxliteApiUrl == "" || cfg.ApiToken == "" {
		return nil, func() {}
	}
	reporter, err := featureusage.NewReporter(cfg.BoxliteApiUrl, cfg.ApiToken, logger)
	if err != nil {
		logger.Warn("Cloud feature usage reporting disabled")
		return nil, func() {}
	}

	ctx, cancel := context.WithCancel(ctx)
	var running sync.WaitGroup
	collector := sshusage.New(ctx, source, reporter.Record, logger)
	running.Add(1)
	go func() {
		defer running.Done()
		reporter.Run(ctx)
	}()
	return collector.Reconcile, func() {
		cancel()
		collector.Close()
		running.Wait()
	}
}

// buildBoxliteClientConfig keeps startup policy mapping separate from runtime
// construction, so configuration can be checked without starting the server.
func buildBoxliteClientConfig(cfg *config.Config, logger *slog.Logger) blclient.ClientConfig {
	var insecureRegs []string
	if cfg.InsecureRegistries != "" {
		for _, r := range strings.Split(cfg.InsecureRegistries, ",") {
			if trimmed := strings.TrimSpace(r); trimmed != "" {
				insecureRegs = append(insecureRegs, trimmed)
			}
		}
	}

	return blclient.ClientConfig{
		Logger:               logger,
		HomeDir:              cfg.BoxliteHomeDir,
		VMM:                  cfg.BoxliteVMM,
		KernelPath:           cfg.KernelPath,
		NativeKernelPath:     cfg.NativeKernelPath,
		ExperimentalFeatures: cfg.ExperimentalFeatures,
		InsecureRegistries:   insecureRegs,
		RegistryProxy: blclient.RegistryProxy{
			Host:     cfg.RegistryProxyHost,
			Username: cfg.RegistryProxyUsername,
			Password: cfg.RegistryProxyPassword,
		},
		AWSRegion:                    cfg.AWSRegion,
		AWSEndpointUrl:               cfg.AWSEndpointUrl,
		AWSAccessKeyId:               cfg.AWSAccessKeyId,
		AWSSecretAccessKey:           cfg.AWSSecretAccessKey,
		VolumeStorageBackend:         cfg.VolumeStorageBackend,
		VolumeCleanupInterval:        cfg.VolumeCleanupInterval,
		VolumeCleanupDryRun:          cfg.VolumeCleanupDryRun,
		VolumeCleanupExclusionPeriod: cfg.VolumeCleanupExclusionPeriod,
	}
}

// archiveStore selects the transport per object URI. GCS initializes its ADC
// client on first use, independently from optional S3 configuration.
func archiveStore(cfg *config.Config, logger *slog.Logger) storage.ArchiveStore {
	return &storage.SchemeArchiveStore{GCS: &storage.GCSArchiveStore{}, S3: s3ArchiveStore(cfg, logger)}
}

// s3ArchiveStore leaves other runner capabilities available without S3.
func s3ArchiveStore(cfg *config.Config, logger *slog.Logger) storage.ArchiveStore {
	if cfg.AWSDefaultBucket == "" {
		logger.Warn("S3 archive store disabled: AWS_DEFAULT_BUCKET is not set")
		return nil
	}

	store, err := storage.NewS3ArchiveStore(storage.S3ArchiveStoreConfig{
		EndpointUrl:     cfg.AWSEndpointUrl,
		Region:          cfg.AWSRegion,
		AccessKeyId:     cfg.AWSAccessKeyId,
		SecretAccessKey: cfg.AWSSecretAccessKey,
		Bucket:          cfg.AWSDefaultBucket,
	})
	if err != nil {
		logger.Warn("S3 archive store disabled: object store client unavailable", "error", err)
		return nil
	}

	return store
}
