// Copyright 2025 BoxLite AI (originally Daytona Platforms Inc.
// Modified by BoxLite AI, 2025-2026
// SPDX-License-Identifier: AGPL-3.0

package proxy

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"maps"
	"net"
	"net/http"
	"os"
	"slices"
	"sync"
	"time"

	apiclient "github.com/boxlite-ai/boxlite/libs/api-client-go"
	"github.com/boxlite-ai/proxy/cmd/proxy/config"
	"github.com/boxlite-ai/proxy/internal"
	"github.com/gin-contrib/cors"
	"github.com/gin-gonic/gin"
	"go.opentelemetry.io/contrib/instrumentation/github.com/gin-gonic/gin/otelgin"
	"golang.org/x/sync/singleflight"

	common_cache "github.com/boxlite-ai/common-go/pkg/cache"
	common_errors "github.com/boxlite-ai/common-go/pkg/errors"
	"github.com/boxlite-ai/common-go/pkg/featureusage"
	common_proxy "github.com/boxlite-ai/common-go/pkg/proxy"
)

type RunnerInfo struct {
	ApiUrl string `json:"apiUrl"`
	ApiKey string `json:"apiKey"`
}

const BOX_AUTH_COOKIE_NAME = "boxlite-box-auth-"
const ACTIVITY_POLL_STOP_KEY = "boxlite-activity-poll-stop"

type activityPollController struct {
	done chan struct{}
	once sync.Once
}

func newActivityPollController() *activityPollController {
	return &activityPollController{done: make(chan struct{})}
}

func (c *activityPollController) stop() {
	c.once.Do(func() { close(c.done) })
}

func stopActivityPoll(ctx *gin.Context) {
	if value, exists := ctx.Get(ACTIVITY_POLL_STOP_KEY); exists {
		if controller, ok := value.(*activityPollController); ok {
			controller.stop()
		}
	}
}

type Proxy struct {
	billing billingAdmission
	config  *config.Config

	apiclient                  *apiclient.APIClient
	runnerCache                common_cache.ICache[RunnerInfo]
	boxRunnerCache             common_cache.ICache[RunnerInfo]
	boxInboundCache            common_cache.ICache[bool]
	boxAuthKeyValidCache       common_cache.ICache[bool]
	boxLastActivityUpdateCache common_cache.ICache[bool]
	previewOpenCache           common_cache.ICache[bool]
	previewOpenOnce            sync.Once
	previewOpenGroup           singleflight.Group
	guestPortTransport         *http.Transport
	wakeGroup                  singleflight.Group
	guestPortGroup             singleflight.Group
	featureUsage               *featureusage.Reporter
	// wakeDeadlines maps a box being woken to the end of its wake budget, so
	// requests that arrive mid-wake join it.
	wakeDeadlines sync.Map
}

func StartProxy(ctx context.Context, config *config.Config) error {
	proxy := &Proxy{
		config: config,
	}

	proxy.apiclient = config.ApiClient
	usageContext, stopUsage := context.WithCancel(ctx)
	defer stopUsage()
	go proxy.pollBilling(usageContext)
	proxy.startFeatureUsage(usageContext)
	proxy.guestPortTransport = proxy.newGuestPortTransport()

	if config.Redis != nil {
		var err error
		proxy.boxRunnerCache, err = common_cache.NewRedisCache[RunnerInfo](config.Redis, "proxy:box-runner-info:")
		if err != nil {
			return err
		}
		proxy.runnerCache, err = common_cache.NewRedisCache[RunnerInfo](config.Redis, "proxy:runner-info:")
		if err != nil {
			return err
		}
		proxy.boxInboundCache, err = common_cache.NewRedisCache[bool](config.Redis, "proxy:box-inbound:")
		if err != nil {
			return err
		}
		proxy.boxAuthKeyValidCache, err = common_cache.NewRedisCache[bool](config.Redis, "proxy:box-auth-key-valid:")
		if err != nil {
			return err
		}
		proxy.boxLastActivityUpdateCache, err = common_cache.NewRedisCache[bool](config.Redis, "proxy:box-last-activity-update:")
		if err != nil {
			return err
		}
	} else {
		proxy.boxRunnerCache = common_cache.NewMapCache[RunnerInfo](ctx)
		proxy.runnerCache = common_cache.NewMapCache[RunnerInfo](ctx)
		proxy.boxInboundCache = common_cache.NewMapCache[bool](ctx)
		proxy.boxAuthKeyValidCache = common_cache.NewMapCache[bool](ctx)
		proxy.boxLastActivityUpdateCache = common_cache.NewMapCache[bool](ctx)
	}

	shutdownWg := &sync.WaitGroup{}

	router := gin.New()
	router.Use(func(ctx *gin.Context) {
		shutdownWg.Add(1)
		ctx.Set(ACTIVITY_POLL_STOP_KEY, newActivityPollController())

		cleanupOnce := sync.Once{}
		cleanup := func() {
			cleanupOnce.Do(func() {
				stopActivityPoll(ctx)
				shutdownWg.Done()
			})
		}

		// Wrap the response writer to monitor connection
		monitor := &common_proxy.ConnectionMonitor{
			ResponseWriter: ctx.Writer,
			OnConnClosed:   cleanup,
		}
		ctx.Writer = monitor

		// For non-WebSocket connections, cleanup on defer
		defer cleanup()

		common_errors.Recovery()(ctx)
	})

	// CONNECT tunnels bypass gin via connectAwareHandler, so they are unspanned.
	router.Use(otelgin.Middleware("boxlite-proxy"))

	router.Use(common_errors.NewErrorMiddleware(func(ctx *gin.Context, err error) common_errors.ErrorResponse {
		return common_errors.ErrorResponse{
			StatusCode: http.StatusInternalServerError,
			Message:    err.Error(),
		}
	}))

	router.Use(func(ctx *gin.Context) {
		if ctx.Request.Header.Get("X-BoxLite-Disable-CORS") == "true" {
			ctx.Request.Header.Del("X-BoxLite-Disable-CORS")
			return
		}

		corsConfig := cors.DefaultConfig()
		corsConfig.AllowOriginFunc = func(origin string) bool {
			return true
		}
		corsConfig.AllowCredentials = true
		corsConfig.AllowHeaders = slices.Collect(maps.Keys(ctx.Request.Header))
		corsConfig.AllowHeaders = append(corsConfig.AllowHeaders, ctx.Request.Header.Values("Access-Control-Request-Headers")...)

		cors.New(corsConfig)(ctx)
	})

	if config.PreviewWarningEnabled {
		router.Use(proxy.browserWarningMiddleware())
	}

	router.Any("/*path", proxy.handleHTTP)

	httpServer := &http.Server{
		Addr:              net.JoinHostPort(os.Getenv("BOXLITE_LISTEN_HOST"), fmt.Sprint(config.ProxyPort)),
		Handler:           sanitizeTunnelRequests(connectAwareHandler(http.HandlerFunc(proxy.handleTunnelConnect), router, shutdownWg)),
		ReadHeaderTimeout: 10 * time.Second,
	}

	listener, err := net.Listen("tcp", httpServer.Addr)
	if err != nil {
		return err
	}

	slog.Info("Proxy server is running", "port", config.ProxyPort)

	serveErr := make(chan error, 1)
	go func() {
		if config.EnableTLS {
			serveErr <- httpServer.ServeTLS(listener, config.TLSCertFile, config.TLSKeyFile)
		} else {
			serveErr <- httpServer.Serve(listener)
		}
	}()

	select {
	case err := <-serveErr:
		return err
	case <-ctx.Done():
		errChan := make(chan error, 1)
		shutdownCtx, cancel := context.WithTimeout(context.Background(), time.Duration(config.ShutdownTimeoutSec)*time.Second)
		defer cancel()

		go func() {
			err := httpServer.Shutdown(shutdownCtx)
			if err != nil {
				errChan <- err
				return
			}

			wgChan := make(chan struct{})

			go func() {
				slog.Info("Waiting for active requests to finish...")
				shutdownWg.Wait()
				slog.Info("All active requests finished, shutting down proxy")
				close(wgChan)
			}()

			select {
			case <-shutdownCtx.Done():
				errChan <- fmt.Errorf("shutdown timeout reached, forcing exit")
			case <-wgChan:
				errChan <- nil
			}

			errChan <- nil
		}()

		return <-errChan
	}
}

// handleHTTP routes one request that is not a CONNECT. The proxy's own
// endpoints answer only on a Host that names no box: under a platform
// subdomain `/health` and `/callback` belong to the user's service.
func (p *Proxy) handleHTTP(ctx *gin.Context) {
	if ctx.Request.Method == "POST" && ctx.Request.URL.Path == ACCEPT_PREVIEW_PAGE_WARNING_PATH {
		handleAcceptProxyWarning(ctx, p.config.ProxyProtocol == "https")
		return
	}

	if _, isAppDomain := p.appDomainHost(ctx.Request.Host); !isAppDomain {
		_, _, _, err := p.parseHost(ctx.Request.Host)
		// if the host is not valid, we don't proxy the request
		if err != nil {
			// GKE and load-balancer probes use IP hosts. Only their read-only
			// health path is a utility route; customer /health still resolves above.
			hostname := bareHost(ctx.Request.Host)
			healthProbe := ctx.Request.Method == http.MethodGet && ctx.Request.URL.Path == "/health" && net.ParseIP(hostname) != nil
			if hostname != bareHost(p.config.ProxyDomain) && !healthProbe {
				ctx.Error(common_errors.NewNotFoundError(errors.New("not found")))
				return
			}
			switch ctx.Request.Method {
			case "GET":
				{
					switch ctx.Request.URL.Path {
					case "/login":
						p.StartTunnelLogin(ctx)
						return
					case "/callback":
						p.AuthCallback(ctx)
						return
					case "/health":
						ctx.JSON(http.StatusOK, gin.H{"status": "ok", "version": internal.Version, "billingSnapshot": p.billing.snapshotStatus()})
						return
					}
				}
			}

			ctx.Error(common_errors.NewNotFoundError(errors.New("not found")))
			return
		}
		if ctx.Request.Method == http.MethodGet && ctx.Request.URL.Path == loginCallbackPath {
			p.FinishTunnelLogin(ctx)
			return
		}
	}

	var release func()
	defer func() {
		if release != nil {
			release()
		}
	}()
	common_proxy.NewProxyRequestHandler(p.GetProxyTarget, func(response *http.Response) error {
		org := boxOwner(ctx.Request.Context()).OrganizationID
		if org == "" || response.StatusCode != http.StatusSwitchingProtocols {
			return nil
		}
		var err error
		upstream := response.Body
		release, err = p.billing.register(org, func() { _ = upstream.Close() })
		return err
	})(ctx)
}

func (p *Proxy) newGuestPortTransport() *http.Transport {
	return &http.Transport{
		ForceAttemptHTTP2:     false,
		MaxIdleConns:          100,
		MaxIdleConnsPerHost:   10,
		IdleConnTimeout:       90 * time.Second,
		ResponseHeaderTimeout: 5 * time.Minute,
		DialContext:           p.dialGuestPort,
	}
}

func connectAwareHandler(connectHandler, next http.Handler, shutdownWg *sync.WaitGroup) http.Handler {
	return http.HandlerFunc(func(writer http.ResponseWriter, request *http.Request) {
		if request.Method == http.MethodConnect {
			shutdownWg.Add(1)
			defer shutdownWg.Done()
			connectHandler.ServeHTTP(writer, request)
			return
		}
		next.ServeHTTP(writer, request)
	})
}
