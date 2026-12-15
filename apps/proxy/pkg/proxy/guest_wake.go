// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package proxy

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"net"
	"net/http"
	"net/url"
	"time"

	common_errors "github.com/boxlite-ai/common-go/pkg/errors"
)

// A stopped box's first request should succeed when the box and its service
// come up within guestWakeBudget. The readiness call and port polling share it.
var guestWakeBudget = 30 * time.Second

const (
	guestDialRetryInterval = 500 * time.Millisecond
	boxStartingRetryAfter  = "3"
	runnerBoxNotRunning    = "box_not_running"
	// ensureReadyMaxGrace gives the API's readiness call headroom beyond
	// guestWakeBudget so its 408 timeout (with boxId/progress) arrives instead
	// of being cut off by a proxy-side deadline race.
	ensureReadyMaxGrace = 5 * time.Second
)

var (
	errBoxStarting = common_errors.NewCustomError(http.StatusServiceUnavailable, "box is starting; retry shortly", "box_starting")
	// A readiness call that failed leaves the start possibly under way.
	errWakeDependency = proxyFailure(http.StatusServiceUnavailable, "box readiness unavailable")
	errWakeTimeout    = proxyFailure(http.StatusGatewayTimeout, "box readiness unavailable")
)

// wakeMayStillStart reports whether a failed readiness call can still end with
// the Box running. Such a failure is answered only after the port never opens;
// any other stops the wake at once.
func wakeMayStillStart(err error) bool {
	return errors.Is(err, errWakeDependency) || errors.Is(err, errWakeTimeout)
}

// runnerTunnelError is a non-200 answer to the runner CONNECT.
type runnerTunnelError struct {
	statusCode int
	code       string
}

func (e *runnerTunnelError) Error() string {
	return fmt.Sprintf("runner CONNECT returned %d %s", e.statusCode, e.code)
}

// dialGuestPortWithWake dials a guest port, waking a stopped box on the way.
// A running box's failure is returned as is. box_not_running triggers one
// ensure-ready call, then a wait for the port while the box replays its cmd.
// A request whose dial fails while that wake is in progress (502: the box runs
// but its service does not listen yet) joins the wake instead of failing.
func (p *Proxy) dialGuestPortWithWake(ctx context.Context, boxID string, port uint16) (net.Conn, error) {
	runnerInfo, err := p.getBoxRunnerInfo(ctx, boxID)
	if err != nil {
		return nil, fmt.Errorf("resolve runner for box %s: %w", boxID, err)
	}
	conn, err := dialRunnerTunnel(ctx, runnerInfo, boxID, port)
	if err == nil {
		return conn, nil
	}
	var deadline time.Time
	var wakeErr error
	switch {
	case isBoxNotRunning(err):
		// The wake outlives this request: the shared poll clears the entry
		// when it ends (waitForGuestPort), so a request that hangs up here
		// leaves the wake joinable for the ones still to come. Requests that
		// start it together share its deadline, so that clearing ends it.
		deadline = p.startWake(boxID)
		wakeErr = p.wakeBox(ctx, boxID, deadline)
		if wakeErr != nil && !wakeMayStillStart(wakeErr) {
			if ctx.Err() == nil {
				p.wakeDeadlines.CompareAndDelete(boxID, deadline) // the box will not start
			}
			return nil, wakeErr
		}
	case p.waking(boxID, &deadline):
	default:
		return nil, err
	}
	if err := p.waitForGuestPort(ctx, runnerInfo, boxID, port, deadline); err != nil {
		if errors.Is(err, errBoxStarting) && wakeErr != nil {
			return nil, wakeErr
		}
		return nil, err
	}
	return dialRunnerTunnel(ctx, runnerInfo, boxID, port)
}

// startWake returns the deadline of boxID's wake, starting one when none is
// within its budget.
func (p *Proxy) startWake(boxID string) time.Time {
	deadline := time.Now().Add(guestWakeBudget)
	for {
		current, loaded := p.wakeDeadlines.LoadOrStore(boxID, deadline)
		if !loaded {
			return deadline
		}
		if time.Now().Before(current.(time.Time)) {
			return current.(time.Time)
		}
		p.wakeDeadlines.CompareAndDelete(boxID, current) // expired: start anew
	}
}

// waking reports whether a wake for boxID is still within its budget, and if
// so sets deadline to that budget's end.
func (p *Proxy) waking(boxID string, deadline *time.Time) bool {
	value, ok := p.wakeDeadlines.Load(boxID)
	if !ok {
		return false
	}
	if !time.Now().Before(value.(time.Time)) {
		p.wakeDeadlines.CompareAndDelete(boxID, value) // a wake nobody polled
		return false
	}
	*deadline = value.(time.Time)
	return true
}

func isBoxNotRunning(err error) bool {
	var tunnelErr *runnerTunnelError
	return errors.As(err, &tunnelErr) && tunnelErr.code == runnerBoxNotRunning
}

// waitForGuestPort polls the runner until the guest port accepts a dial.
// Concurrent requests for one port share a poll, so a page that loads many
// assets from a waking box sends one dial per interval, not one per asset.
// The poll closes the connection it gets, and each request dials its own.
func (p *Proxy) waitForGuestPort(ctx context.Context, runnerInfo *RunnerInfo, boxID string, port uint16, deadline time.Time) error {
	key := fmt.Sprintf("%s:%d", boxID, port)
	result := p.guestPortGroup.DoChan(key, func() (any, error) {
		// Detached so one client hanging up does not fail the others.
		pollCtx, cancel := context.WithDeadline(context.WithoutCancel(ctx), deadline)
		defer cancel()
		// The wake ends with this poll, not with any one request waiting on it.
		defer p.wakeDeadlines.CompareAndDelete(boxID, deadline)
		return nil, pollGuestPort(pollCtx, runnerInfo, boxID, port)
	})
	select {
	case <-ctx.Done():
		return ctx.Err()
	case r := <-result:
		return r.Err
	}
}

// pollGuestPort retries the dial while the box is still starting (the runner
// answers box_not_running) or its service does not listen yet (502).
func pollGuestPort(ctx context.Context, runnerInfo *RunnerInfo, boxID string, port uint16) error {
	for {
		conn, err := dialRunnerTunnel(ctx, runnerInfo, boxID, port)
		if err == nil {
			conn.Close()
			return nil
		}
		var tunnelErr *runnerTunnelError
		if !errors.As(err, &tunnelErr) {
			if ctx.Err() != nil {
				return errBoxStarting
			}
			return err
		}
		if tunnelErr.code != runnerBoxNotRunning && tunnelErr.statusCode != http.StatusBadGateway {
			return err
		}
		select {
		case <-ctx.Done():
			return errBoxStarting
		case <-time.After(guestDialRetryInterval):
		}
	}
}

// wakeBox shares one API call per Box. The API's state-change lock dedupes
// across proxy replicas.
func (p *Proxy) wakeBox(ctx context.Context, boxID string, deadline time.Time) error {
	key := boxID
	if replacement, _ := ctx.Value(activeReplacementKey{}).(bool); replacement {
		key += ":replacement"
	}
	result := p.wakeGroup.DoChan(key, func() (any, error) {
		// Detached so one client hanging up does not fail the others. Allow a
		// short grace past deadline so the API's own readiness timeout (408)
		// can arrive before the proxy cancels the HTTP call.
		grace := min(ensureReadyMaxGrace, guestWakeBudget/2)
		wakeCtx, cancel := context.WithDeadline(context.WithoutCancel(ctx), deadline.Add(grace))
		defer cancel()
		return nil, p.requestEnsureReady(wakeCtx, boxID)
	})
	select {
	case <-ctx.Done():
		return ctx.Err()
	case r := <-result:
		return r.Err
	}
}

// requestEnsureReady asks the API to start the Box. It returns nil once the API
// accepted, the refusal itself when nothing a retry can change is left (the
// Box's recorded failure, a policy that forbids the start, or the proxy's own
// credential refused), or a failure wrapping errWakeDependency or errWakeTimeout
// when the start may already be under way: the caller keeps polling and reports
// that failure only if the port never opens.
func (p *Proxy) requestEnsureReady(ctx context.Context, boxID string) error {
	configuration := p.apiclient.GetConfig()
	endpoint, err := url.JoinPath(configuration.Servers[0].URL, "preview", boxID, "ensure-ready")
	if err != nil {
		slog.ErrorContext(ctx, "invalid ensure-ready endpoint", "box", boxID)
		return errWakeDependency
	}
	request, err := http.NewRequestWithContext(ctx, http.MethodPost, endpoint, nil)
	if err != nil {
		slog.ErrorContext(ctx, "invalid ensure-ready request", "box", boxID)
		return errWakeDependency
	}
	if replacement, _ := ctx.Value(activeReplacementKey{}).(bool); replacement {
		request.Header.Set(activeReplacementHeader, "1")
	}
	request.Header.Set("Authorization", configuration.DefaultHeader["Authorization"])
	client := configuration.HTTPClient
	if client == nil {
		client = http.DefaultClient
	}
	response, err := client.Do(request)
	if err != nil {
		timeout := timedOut(err)
		slog.WarnContext(ctx, "ensure-ready request failed", "box", boxID, "timeout", timeout)
		if timeout {
			return errWakeTimeout
		}
		return errWakeDependency
	}
	defer response.Body.Close()
	switch response.StatusCode {
	case http.StatusNoContent, http.StatusOK, http.StatusAccepted:
		return nil
	}
	body := readAPIError(response)
	if response.StatusCode == http.StatusForbidden && body.Code == errInsufficientBalance.Code {
		return errInsufficientBalance
	}
	if proxyCredentialRejected(response.StatusCode, body) {
		return proxyFailure(http.StatusServiceUnavailable, "box readiness unavailable")
	}
	failure := classifyPreviewAPIError(response.StatusCode, body, response.Header.Get("Retry-After"))
	switch response.StatusCode {
	case http.StatusBadRequest, http.StatusForbidden, http.StatusNotFound, http.StatusRequestTimeout,
		http.StatusConflict, http.StatusUnprocessableEntity, http.StatusTooManyRequests:
		if failure == nil {
			return proxyFailure(response.StatusCode, http.StatusText(response.StatusCode))
		}
		return failure
	}
	// A typed server failure or any failure attributed to a Box (boxId or
	// recoverable present) is a deterministic refusal, not an ambiguous start.
	if failure != nil && (failure.StatusCode == http.StatusInternalServerError || failure.BoxID != "" || failure.Recoverable != nil) {
		return failure
	}
	// An ambiguous dependency failure can follow a successful start. Keep
	// polling and report the API failure only if the guest port never opens.
	if failure != nil {
		return errors.Join(failure, errWakeDependency)
	}
	slog.WarnContext(ctx, "unexpected ensure-ready response", "box", boxID, "status", response.StatusCode)
	return errWakeDependency
}

// guestDialFailure turns a dial error into the response the client gets, and
// sets Retry-After on header when retrying the same request can succeed.
func guestDialFailure(header http.Header, err error) *common_errors.CustomError {
	var custom *common_errors.CustomError
	if errors.As(err, &custom) {
		if header != nil && (custom == errBoxStarting || wakeMayStillStart(custom)) {
			header.Set("Retry-After", boxStartingRetryAfter)
		}
		return custom
	}
	var notFound *common_errors.NotFoundError
	if errors.As(err, &notFound) {
		return proxyFailure(http.StatusNotFound, notFound.Error())
	}
	return dependencyFailure(err, http.StatusBadGateway, "box unreachable")
}
