// Copyright 2025 BoxLite AI (originally Daytona Platforms Inc.
// Modified by BoxLite AI, 2025-2026
// SPDX-License-Identifier: AGPL-3.0

package proxy

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"net"
	"net/http"
	"net/url"
	"strconv"
	"strings"
	"time"

	apiclient "github.com/boxlite-ai/boxlite/libs/api-client-go"
	common_errors "github.com/boxlite-ai/common-go/pkg/errors"
	common_proxy "github.com/boxlite-ai/common-go/pkg/proxy"
	"github.com/boxlite-ai/common-go/pkg/utils"
	"github.com/gin-gonic/gin"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/trace"
)

const (
	activityUpdateTimeout    = 10 * time.Second
	directPreviewBoxIDLength = 12
	directPreviewBoxIDPrefix = "d-"

	// Only rejections are cached. A cached acceptance is what a revoked credential
	// rides on: nothing evicts these entries, and with config.Redis unset the cache
	// is in-process and out of the API's reach entirely, so any TTL at all is a
	// window in which a deleted key still reaches the box. The API rechecks the
	// credential's organization, current membership and resource permissions.
	//
	// A rejection is not what a revoked credential rides on, so shortening it
	// alongside the acceptance would only send repeated bad credentials back to the
	// API more often. It keeps the TTL both verdicts shared before. The ceiling is
	// the other direction: a caller who has just been granted access waits this
	// long behind the cached refusal.
	authInvalidCacheTTL = 2 * time.Minute
)

func (p *Proxy) GetProxyTarget(ctx *gin.Context) (*common_proxy.RequestTarget, error) {
	targetPath := requestEscapedPath(ctx.Request.URL, ctx.Param("path"))

	// A platform subdomain carries no port or box in its name: the API says
	// which port it routes to, and its answer already applies the tunnel,
	// inbound and box-state checks below. Nothing here signs a user in.
	if hostname, ok := p.appDomainHost(ctx.Request.Host); ok {
		target, err := p.resolveAppDomain(ctx.Request.Context(), hostname)
		if errors.Is(err, errInsufficientBalance) {
			writeBillingRefusal(ctx.Writer, ctx.Request)
			return nil, err
		}
		if errors.Is(err, errAppDomainNotFound) {
			ctx.Error(proxyFailure(http.StatusNotFound, "not found: "+err.Error()))
			return nil, err
		}
		if err != nil {
			ctx.Error(dependencyFailure(err, http.StatusBadGateway, err.Error()))
			return nil, err
		}
		if target.Type == "app" {
			result, err := p.appGatewayTarget(ctx, target.EnvironmentID, targetPath)
			if err != nil {
				ctx.Error(proxyFailure(http.StatusInternalServerError, "cannot construct app gateway target"))
			}
			return result, err
		}
		// Named domains admit only public tunnels. Strip the same platform
		// credentials as the generated public URL before reaching the guest.
		ctx.Request.Header.Del(platformAuthorizationHeader)
		ctx.Request.Header.Del(accessTokenHeader)
		stripPlatformCookies(ctx.Request)
		setBoxOwner(ctx.Request, target.boxBillingOwner)
		return p.forwardToGuest(ctx, target.BoxID, target.Port, targetPath)
	}

	// Extract port and box ID from the host header.
	// Expected format: 1234-<boxId>.proxy.domain
	targetPort, boxId, _, err := p.parseHost(ctx.Request.Host)
	if err != nil {
		ctx.Error(proxyFailure(http.StatusBadRequest, "bad request: "+err.Error()))
		return nil, err
	}

	if boxId == "" {
		err := proxyFailure(http.StatusBadRequest, "bad request: box ID is required")
		ctx.Error(err)
		return nil, err
	}

	if decodedBoxId, ok, decodeErr := decodeDirectPreviewBoxID(boxId); decodeErr != nil {
		ctx.Error(proxyFailure(http.StatusBadRequest, "bad request: "+decodeErr.Error()))
		return nil, decodeErr
	} else if ok {
		boxId = decodedBoxId
	}

	inboundEnabled, err := p.getBoxInboundEnabled(ctx.Request.Context(), boxId)
	if err != nil {
		ctx.Error(err)
		return nil, err
	}

	if !*inboundEnabled {
		err := proxyFailure(http.StatusForbidden, "box inbound access is disabled")
		ctx.Error(err)
		return nil, err
	}
	ctx.Request = ctx.Request.WithContext(context.WithValue(ctx.Request.Context(), clientIPContextKey{}, ctx.ClientIP()))
	if authErr := p.authorizeTunnel(ctx.Writer, ctx.Request, boxId, targetPort); authErr != nil {
		if authErr == errInsufficientBalance {
			writeBillingRefusal(ctx.Writer, ctx.Request)
			return nil, authErr
		}
		if authErr.Message == "private tunnel requires an API key, JWT, or access token" && ctx.Request.Method == http.MethodGet && strings.Contains(ctx.Request.Header.Get("Accept"), "text/html") && p.config.Oidc.ClientId != "" {
			location, err := p.getAuthUrl(ctx, boxId)
			if err != nil {
				ctx.Error(err)
				return nil, err
			}
			ctx.Redirect(http.StatusFound, location)
			return nil, authErr
		}
		ctx.Error(authErr)
		return nil, authErr
	}
	return p.forwardToGuest(ctx, boxId, targetPort, targetPath)
}

// forwardToGuest is the tail every admitted request shares, whichever
// hostname shape admitted it: trace stamp, activity renewal, forwarded
// headers, and the routing key the guest transport dials.
func (p *Proxy) forwardToGuest(ctx *gin.Context, boxId string, targetPort uint16, targetPath string) (*common_proxy.RequestTarget, error) {
	replacement := p.isReplacementCall(ctx.Request)
	if replacement {
		ctx.Request = ctx.Request.WithContext(context.WithValue(ctx.Request.Context(), activeReplacementKey{}, true))
	}
	// Stamp the API's span vocabulary (boxlite.* — see the API's
	// ObservabilityContextInterceptor) so one key filters a box across
	// services. The Box owner comes from the service-authenticated lookup.
	trace.SpanFromContext(ctx.Request.Context()).SetAttributes(
		attribute.String("boxlite.box_id", boxId),
	)

	controllerValue, exists := ctx.Get(ACTIVITY_POLL_STOP_KEY)
	controller, ok := controllerValue.(*activityPollController)
	if !exists || !ok {
		controller = newActivityPollController()
		ctx.Set(ACTIVITY_POLL_STOP_KEY, controller)
	}
	activityCtx := context.WithoutCancel(ctx.Request.Context())
	go p.updateLastActivity(activityCtx, boxId, true, controller.done)

	forwardedProto := "http"
	if p.config != nil && p.config.ProxyProtocol != "" {
		forwardedProto = p.config.ProxyProtocol
	}
	forwardedHost := ctx.Request.Host
	forwardedPort := forwardedPortFromHost(forwardedHost, forwardedProto)

	headers := map[string]string{
		"X-Forwarded-Host":  forwardedHost,
		"X-Forwarded-Proto": forwardedProto,
		"X-Forwarded-Port":  forwardedPort,
	}

	target, err := url.Parse("http://" + net.JoinHostPort(boxId, strconv.Itoa(int(targetPort))) + targetPath)
	if err != nil {
		ctx.Error(proxyFailure(http.StatusInternalServerError, "cannot construct guest target"))
		return nil, fmt.Errorf("failed to parse guest target URL: %w", err)
	}
	if ctx.Request.Method == http.MethodGet && ctx.Request.Header.Get("Sec-Fetch-Mode") == "navigate" && ctx.Request.Header.Get("Sec-Fetch-Dest") == "document" {
		go p.recordPreviewOpen(activityCtx, boxId)
	}
	return &common_proxy.RequestTarget{
		URL:     target,
		Host:    forwardedHost,
		Headers: headers,
		Transport: featureUsageTransport{
			next:     guestCookieTransport{next: p.guestPortTransport},
			reporter: p.featureUsage,
			boxID:    boxId,
		},
		ErrorHandler: func(writer http.ResponseWriter, _ *http.Request, err error) {
			if errors.Is(err, errInsufficientBalance) {
				writeBillingRefusal(writer, ctx.Request)
				return
			}
			ctx.Error(guestDialFailure(writer.Header(), err))
		},
	}, nil
}

func (p *Proxy) dialGuestPort(ctx context.Context, network string, address string) (net.Conn, error) {
	if network != "tcp" && network != "tcp4" && network != "tcp6" {
		return nil, fmt.Errorf("unsupported network %q", network)
	}
	boxID, rawPort, err := net.SplitHostPort(address)
	if err != nil {
		return nil, fmt.Errorf("parse guest endpoint: %w", err)
	}
	port, err := strconv.ParseUint(rawPort, 10, 16)
	if err != nil || port == 0 {
		return nil, fmt.Errorf("invalid guest port %q", rawPort)
	}
	return p.dialGuestPortWithWake(ctx, boxID, uint16(port))
}

func requestEscapedPath(requestURL *url.URL, fallbackPath string) string {
	path := fallbackPath
	if requestURL != nil && requestURL.EscapedPath() != "" {
		path = requestURL.EscapedPath()
	}
	if path == "" {
		return "/"
	}
	if !strings.HasPrefix(path, "/") {
		return "/" + path
	}
	return path
}

func forwardedPortFromHost(host string, proto string) string {
	if _, port, err := net.SplitHostPort(host); err == nil {
		return port
	}
	if strings.EqualFold(proto, "https") {
		return "443"
	}
	if strings.EqualFold(proto, "http") {
		return "80"
	}
	return ""
}

func (p *Proxy) getBoxRunnerInfo(ctx context.Context, boxId string) (*RunnerInfo, error) {
	runnerInfo, err := p.boxRunnerCache.Get(ctx, boxId)
	if err == nil {
		return runnerInfo, nil
	}

	var runner *apiclient.RunnerFull
	err = utils.RetryWithExponentialBackoff(ctx, "getBoxRunnerInfo", proxyMaxRetries, proxyBaseDelay, proxyMaxDelay, func() error {
		r, response, e := p.apiclient.RunnersAPI.GetRunnerByBoxId(context.Background(), boxId).Execute()
		if response != nil && (response.StatusCode == http.StatusUnauthorized || response.StatusCode == http.StatusForbidden) {
			return &utils.NonRetryableError{Err: proxyFailure(http.StatusServiceUnavailable, "runner lookup unavailable")}
		}
		runner = r
		openapiErr := common_errors.ConvertOpenAPIError(e)

		if openapiErr != nil && !common_errors.IsRetryableOpenAPIError(openapiErr) {
			return &utils.NonRetryableError{Err: openapiErr}
		}

		return openapiErr
	})
	if err != nil {
		return nil, err
	}

	if runner.ProxyUrl == nil {
		return nil, errors.New("runner proxy URL not found")
	}

	info := RunnerInfo{
		ApiUrl: *runner.ProxyUrl,
		ApiKey: runner.ApiKey,
	}

	err = p.boxRunnerCache.Set(ctx, boxId, info, 2*time.Minute)
	if err != nil {
		slog.ErrorContext(ctx, "Failed to set runner info in cache", "box", boxId, "error", err)
	}

	return &info, nil
}

// getBoxInboundEnabled caches only a successfully decoded inbound mode.
func (p *Proxy) getBoxInboundEnabled(ctx context.Context, boxId string) (*bool, error) {
	cached, err := p.boxInboundCache.Get(ctx, boxId)
	if err == nil {
		return cached, nil
	}

	var enabled bool
	err = utils.RetryWithExponentialBackoff(ctx, "getBoxInboundMode", proxyMaxRetries, proxyBaseDelay, proxyMaxDelay, func() error {
		mode, response, err := p.apiclient.PreviewAPI.GetBoxInboundMode(context.Background(), boxId).Execute()
		if err != nil {
			if response == nil {
				return dependencyFailure(err, http.StatusServiceUnavailable, "box inbound mode unavailable")
			}
			if response.StatusCode == http.StatusOK {
				return &utils.NonRetryableError{Err: dependencyFailure(err, http.StatusBadGateway, "invalid box inbound mode response")}
			}
			body := readAPIError(response)
			if proxyCredentialRejected(response.StatusCode, body) {
				return &utils.NonRetryableError{Err: proxyFailure(http.StatusServiceUnavailable, "box inbound mode unavailable")}
			}
			if failure := classifyPreviewAPIError(response.StatusCode, body, response.Header.Get("Retry-After")); failure != nil {
				if failure.IsRetryable() {
					return failure
				}
				return &utils.NonRetryableError{Err: failure}
			}
			if response.StatusCode == http.StatusNotFound {
				return &utils.NonRetryableError{Err: proxyFailure(http.StatusNotFound, "box not found")}
			}
			return proxyFailure(http.StatusServiceUnavailable, "box inbound mode unavailable")
		}
		// The API sends a plain string. The generated client also accepts
		// JSON string responses and returns their original body.
		mode = strings.TrimSpace(mode)
		if strings.HasPrefix(mode, `"`) {
			if err := json.Unmarshal([]byte(mode), &mode); err != nil {
				return &utils.NonRetryableError{Err: proxyFailure(http.StatusBadGateway, "invalid box inbound mode response")}
			}
		}
		switch apiclient.NetworkMode(mode) {
		case apiclient.NETWORKMODE_ENABLED:
			enabled = true
		case apiclient.NETWORKMODE_DISABLED:
			enabled = false
		default:
			return &utils.NonRetryableError{Err: proxyFailure(http.StatusBadGateway, "invalid box inbound mode response")}
		}
		return nil
	})
	if err != nil {
		return nil, guestDialFailure(nil, err)
	}

	if cacheErr := p.boxInboundCache.Set(ctx, boxId, enabled, 3*time.Second); cacheErr != nil {
		slog.ErrorContext(ctx, "Failed to set box inbound mode in cache", "error", cacheErr)
	}

	return &enabled, nil
}

// validateAndCache asks the API about a platform credential and returns the
// refusal the client gets, or nil when the credential is accepted. A refusal is
// cached with its category, so a repeated bad credential costs no API call and
// still answers 403 or 404 rather than a generic 401.
func (p *Proxy) validateAndCache(
	ctx context.Context,
	boxId string,
	authKey string,
	apiValidation func() (*common_errors.CustomError, error),
) (*common_errors.CustomError, error) {
	cacheKey := fmt.Sprintf("%s:%x", boxId, sha256.Sum256([]byte(authKey)))
	cached, err := p.boxAuthKeyValidCache.Get(ctx, cacheKey)
	if err == nil {
		return cached, nil
	}

	var refusal *common_errors.CustomError
	validationErr := utils.RetryWithExponentialBackoff(ctx, "validateAndCache", proxyMaxRetries, proxyBaseDelay, proxyMaxDelay, func() error {
		result, err := apiValidation()
		if err != nil {
			return err
		}
		refusal = result
		return nil
	})
	if validationErr != nil {
		return nil, validationErr
	}

	// Acceptances are deliberately not cached -- see authInvalidCacheTTL.
	if refusal != nil {
		if err := p.boxAuthKeyValidCache.Set(ctx, cacheKey, *refusal, authInvalidCacheTTL); err != nil {
			slog.ErrorContext(ctx, "Failed to set box auth key valid in cache", "error", err)
		}
	}

	return refusal, nil
}

// parseHost returns the target port as a number, so every caller compares one
// canonical form: a label like "03000" is port 3000.
func (p *Proxy) parseHost(host string) (targetPort uint16, boxId string, baseHost string, err error) {
	if !p.generatedDomainHost(host) {
		return 0, "", "", errors.New("host is outside the generated tunnel namespace")
	}
	// Extract port and box ID from the host header
	// Expected format: 1234-some-id-uuid.proxy.domain
	if host == "" {
		return 0, "", "", errors.New("host is required")
	}

	// Split the host to extract the port and box ID
	parts := strings.Split(host, ".")
	if len(parts) == 0 {
		return 0, "", "", errors.New("invalid host format")
	}

	if len(parts) < 2 {
		return 0, "", "", errors.New("invalid host format: must have subdomain")
	}

	// Extract port from the first part (e.g., "1234-some-id-uuid")
	hostPrefix := parts[0]
	before, after, ok := strings.Cut(hostPrefix, "-")
	if !ok {
		return 0, "", "", errors.New("invalid host format: port and box ID not found")
	}

	port, err := strconv.ParseUint(before, 10, 16)
	if err != nil || port == 0 {
		return 0, "", "", fmt.Errorf("invalid port '%s': must be 1-65535", before)
	}

	boxId = after
	// Join remaining parts to form the base domain (e.g., "proxy.domain")
	baseHost = strings.Join(parts[1:], ".")

	return uint16(port), boxId, baseHost, nil
}

func decodeDirectPreviewBoxID(value string) (string, bool, error) {
	encoded, ok := strings.CutPrefix(value, directPreviewBoxIDPrefix)
	if !ok {
		return value, false, nil
	}

	decoded, err := hex.DecodeString(encoded)
	if err != nil {
		return value, false, nil
	}
	if len(decoded) == 0 {
		return "", true, errors.New("invalid direct preview box ID: empty decoded box ID")
	}

	boxId := string(decoded)
	if !isValidDirectPreviewBoxID(boxId) {
		return "", true, errors.New("invalid direct preview box ID")
	}

	return boxId, true, nil
}

func isValidDirectPreviewBoxID(value string) bool {
	if len(value) != directPreviewBoxIDLength {
		return false
	}
	for _, ch := range value {
		if (ch >= '0' && ch <= '9') || (ch >= 'A' && ch <= 'Z') || (ch >= 'a' && ch <= 'z') {
			continue
		}
		return false
	}
	return true
}

func (p *Proxy) updateLastActivity(ctx context.Context, boxId string, shouldPoll bool, done <-chan struct{}) {
	const pollInterval = 50 * time.Second
	if shouldPoll {
		go func() {
			ticker := time.NewTicker(pollInterval)
			defer ticker.Stop()
			for {
				select {
				case <-ticker.C:
					p.updateLastActivity(ctx, boxId, false, done)
				case <-done:
					return
				}
			}
		}()
	}

	owner := boxOwner(ctx)
	updateCtx, cancel := context.WithTimeout(ctx, activityUpdateTimeout)
	defer cancel()

	cached, err := p.boxLastActivityUpdateCache.Has(updateCtx, boxId)
	if err != nil {
		slog.ErrorContext(updateCtx, "failed to check last activity cache", "box", boxId, "error", err)
		return
	}

	if !cached {
		headers := owner.activityHeaders()
		response, err := p.serviceRequest(updateCtx, http.MethodPost, headers, "box", boxId, "last-activity")
		if err == nil {
			response.Body.Close()
			if response.StatusCode >= 300 {
				err = fmt.Errorf("HTTP %d", response.StatusCode)
			}
		}
		if err != nil {
			if !errors.Is(err, context.Canceled) && !errors.Is(err, context.DeadlineExceeded) {
				slog.ErrorContext(updateCtx, "failed to update last activity", "box", boxId, "error", err)
			}
			return
		}
		if err := p.boxLastActivityUpdateCache.Set(updateCtx, boxId, true, pollInterval-5*time.Second); err != nil {
			slog.ErrorContext(updateCtx, "failed to cache last activity update", "box", boxId, "error", err)
		}
	}
}
