// Copyright 2025 BoxLite AI (originally Daytona Platforms Inc.
// Modified by BoxLite AI, 2025-2026
// SPDX-License-Identifier: AGPL-3.0

//	@title			BoxLite Runner API
//	@version		v0.0.0-dev
//	@description	BoxLite Runner API

//	@securityDefinitions.apikey	Bearer
//	@in							header
//	@name						Authorization
//	@description				Type "Bearer" followed by a space and an API token.

//	@Security	Bearer

package api

import (
	"context"
	"fmt"
	"log/slog"
	"net"
	"net/http"
	"os"
	"time"

	"github.com/boxlite-ai/runner/cmd/runner/config"
	"github.com/boxlite-ai/runner/internal"
	"github.com/boxlite-ai/runner/pkg/api/controllers"
	"github.com/boxlite-ai/runner/pkg/api/docs"
	"github.com/boxlite-ai/runner/pkg/api/middlewares"
	"github.com/boxlite-ai/runner/pkg/common"
	"github.com/prometheus/client_golang/prometheus/promhttp"
	"go.opentelemetry.io/contrib/instrumentation/github.com/gin-gonic/gin/otelgin"

	"github.com/gin-gonic/gin"
	"github.com/gin-gonic/gin/binding"

	common_errors "github.com/boxlite-ai/common-go/pkg/errors"
	"github.com/boxlite-ai/common-go/pkg/log"
	sloggin "github.com/samber/slog-gin"

	swaggerfiles "github.com/swaggo/files"
	ginSwagger "github.com/swaggo/gin-swagger"
)

type ApiServerConfig struct {
	Logger               *slog.Logger
	ApiPort              int
	ApiToken             string
	TLSCertFile          string
	TLSKeyFile           string
	EnableTLS            bool
	LogRequests          bool
	DirectCreateExecutor controllers.DirectCreateExecutor
}

func NewApiServer(config ApiServerConfig) *ApiServer {
	return &ApiServer{
		logger:               config.Logger.With(slog.String("component", "server")),
		apiPort:              config.ApiPort,
		apiToken:             config.ApiToken,
		tlsCertFile:          config.TLSCertFile,
		tlsKeyFile:           config.TLSKeyFile,
		enableTLS:            config.EnableTLS,
		logRequests:          config.LogRequests,
		directCreateExecutor: config.DirectCreateExecutor,
		listening:            make(chan struct{}),
		completeOutbound:     controllers.NewCompleteOutboundHandlers(nil),
	}
}

type ApiServer struct {
	logger               *slog.Logger
	apiPort              int
	apiToken             string
	tlsCertFile          string
	tlsKeyFile           string
	enableTLS            bool
	httpServer           *http.Server
	router               *gin.Engine
	logRequests          bool
	directCreateExecutor controllers.DirectCreateExecutor
	completeOutbound     controllers.CompleteOutboundHandlers
	listening            chan struct{}
}

// Ready closes when the HTTP listener is bound. The poller waits on it before
// its startup IN_PROGRESS replay so a direct dispatch accepted during startup
// registers in the shared job dedupe cache before the replay can see the job.
func (a *ApiServer) Ready() <-chan struct{} {
	return a.listening
}

func (a *ApiServer) Start(ctx context.Context) error {
	docs.SwaggerInfo.Description = "BoxLite Runner API"
	docs.SwaggerInfo.Title = "BoxLite Runner API"
	docs.SwaggerInfo.BasePath = "/"
	docs.SwaggerInfo.Version = internal.Version

	address := net.JoinHostPort(os.Getenv("BOXLITE_LISTEN_HOST"), fmt.Sprint(a.apiPort))
	connection, err := net.Dial("tcp", address)
	if err == nil {
		connection.Close()
		return fmt.Errorf("cannot start API server, port %d is already in use", a.apiPort)
	}

	binding.Validator = new(DefaultValidator)

	gin.DefaultWriter = &log.InfoLogWriter{}
	gin.DefaultErrorWriter = &log.ErrorLogWriter{}

	a.router = gin.New()
	a.router.Use(common_errors.Recovery())

	gin.SetMode(gin.ReleaseMode)
	if config.GetEnvironment() == "development" {
		gin.SetMode(gin.DebugMode)
	}

	if a.logRequests {
		a.router.Use(sloggin.New(a.logger))
	}
	a.router.Use(otelgin.Middleware("boxlite-runner"))
	a.router.Use(common_errors.NewErrorMiddleware(common.HandlePossibleDockerError))
	a.router.Use(middlewares.RecoverableErrorsMiddleware())

	public := a.router.Group("/")
	public.GET("", controllers.HealthCheck)

	if config.GetEnvironment() == "development" {
		public.GET("/api/*any", ginSwagger.WrapHandler(swaggerfiles.Handler))
	}

	protected := a.router.Group("/")
	protected.Use(middlewares.AuthMiddleware(a.apiToken))

	metricsController := protected.Group("/metrics")
	{
		metricsController.GET("", gin.WrapH(promhttp.Handler()))
	}

	infoController := protected.Group("/info")
	{
		infoController.GET("", controllers.RunnerInfo)
	}

	boxControllerLogger := a.logger.With(slog.String("component", "box_controller"))
	boxController := protected.Group("/boxes")
	{
		boxController.POST("", controllers.Create)
		boxController.GET("/:boxId", controllers.Info)
		boxController.POST("/:boxId/destroy", controllers.Destroy)
		boxController.POST("/:boxId/start", controllers.Start)
		boxController.POST("/:boxId/stop", controllers.Stop)
		boxController.POST("/:boxId/recover", controllers.Recover)
		boxController.POST("/:boxId/is-recoverable", controllers.IsRecoverable)
		boxController.POST("/:boxId/network-settings", controllers.UpdateNetworkSettings)
	}

	// BoxLite REST API — exec, files, metrics
	boxliteApi := protected.Group("/v1/boxes")
	protected.GET("/v1/runner/complete-outbound/readiness", controllers.HostedOutboundReadiness)
	{
		boxliteApi.POST("/:boxId/exec", controllers.BoxliteExec)
		boxliteApi.GET("/:boxId/executions", controllers.BoxliteListExecutions)
		boxliteApi.GET("/:boxId/executions/:execId", controllers.BoxliteGetExecution)
		boxliteApi.DELETE("/:boxId/executions/:execId", controllers.BoxliteExecKill)
		boxliteApi.GET("/:boxId/executions/:execId/attach", controllers.BoxliteExecAttach)
		boxliteApi.POST("/:boxId/executions/:execId/signal", controllers.BoxliteExecSignal)
		boxliteApi.POST("/:boxId/executions/:execId/resize", controllers.BoxliteExecResize)
		boxliteApi.PUT("/:boxId/files", controllers.BoxliteFileUpload)
		boxliteApi.GET("/:boxId/files", controllers.BoxliteFileDownload)
		boxliteApi.GET("/:boxId/metrics", controllers.BoxliteMetrics)
		boxliteApi.PUT("/:boxId/network/outbound", controllers.BoxliteSetOutboundNetwork)
		boxliteApi.GET("/:boxId/network/outbound", controllers.BoxliteGetOutboundNetwork)
		boxliteApi.GET("/:boxId/network/outbound/status", controllers.BoxliteOutboundStatus)
		boxliteApi.PUT("/:boxId/network/outbound/snapshot", controllers.BoxliteReplaceOutboundSnapshot)
		boxliteApi.PUT("/:boxId/network/outbound/recovery", controllers.BoxliteRecoverOutboundSnapshot)
		boxliteApi.POST("/:boxId/network/outbound/complete/prepare-create", a.completeOutbound.PrepareCreate)
		boxliteApi.POST("/:boxId/network/outbound/complete/create", a.completeOutbound.Create)
		boxliteApi.POST("/:boxId/network/outbound/complete/cancel-create", a.completeOutbound.CancelCreate)
		boxliteApi.POST("/:boxId/network/outbound/complete/replace-control", a.completeOutbound.ReplaceControl)
		boxliteApi.POST("/:boxId/network/outbound/complete/rebuild", a.completeOutbound.Rebuild)
		boxliteApi.GET("/:boxId/network/outbound/complete", a.completeOutbound.Snapshot)
		boxliteApi.GET("/:boxId/network/outbound/complete/status", a.completeOutbound.Status)
		boxliteApi.POST("/:boxId/ssh", controllers.BoxliteSSHConfigure)
		boxliteApi.POST("/:boxId/ssh/enable", controllers.BoxliteSSHEnable)
		boxliteApi.GET("/:boxId/ssh", controllers.BoxliteSSHStatus)
		boxliteApi.DELETE("/:boxId/ssh", controllers.BoxliteSSHDisable)
		boxliteApi.Handle(http.MethodConnect, "/:boxId/network/tunnel", controllers.BoxliteNetworkTunnel(boxControllerLogger))
	}
	if a.directCreateExecutor != nil {
		protected.POST("/internal/jobs/:jobId/direct-create", controllers.DirectCreate(a.directCreateExecutor))
	}

	a.httpServer = &http.Server{
		Addr:    address,
		Handler: a.router,
	}

	listener, err := net.Listen("tcp", a.httpServer.Addr)
	if err != nil {
		return err
	}
	// Bound before Serve: everything after this point is reachable from clients.
	close(a.listening)

	errChan := make(chan error)
	go func() {
		if a.enableTLS {
			// Start HTTPS server
			errChan <- a.httpServer.ServeTLS(listener, a.tlsCertFile, a.tlsKeyFile)
		} else {
			// Start HTTP server
			errChan <- a.httpServer.Serve(listener)
		}
	}()

	return <-errChan
}

func (a *ApiServer) Stop() {
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	if err := a.httpServer.Shutdown(ctx); err != nil {
		a.logger.Error("Failed to shutdown API server", "error", err)
	}
}
