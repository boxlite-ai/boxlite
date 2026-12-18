// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package poller

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"net/url"
	"sync"
	"time"

	"github.com/boxlite-ai/runner/pkg/api/dto"
	bl "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/boxlite-ai/runner/pkg/runner/v2/executor"
)

var errProxyExchange = errors.New("V2 proxy exchange unavailable")

type proxyExecutor interface {
	ExecuteProxyBoot(context.Context, executor.ProxyWork, executor.ProxyAuthorize) (executor.ProxyBootResult, error)
}

type proxyPoller struct {
	base     *url.URL
	token    string
	http     *http.Client
	executor proxyExecutor
}

func newProxyPoller(address, token string, worker proxyExecutor) *proxyPoller {
	base, err := url.Parse(address)
	if err != nil || base.Scheme != "https" || base.Hostname() == "" || base.User != nil ||
		base.RawQuery != "" || base.Fragment != "" || token == "" || worker == nil {
		return nil
	}
	return &proxyPoller{base.JoinPath("runners", "protected-bootstrap"), token, &http.Client{
		Timeout:       12 * time.Second,
		CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse },
	}, worker}
}

func (p *proxyPoller) post(ctx context.Context, action string, body, result any) error {
	raw, err := json.Marshal(body)
	if err != nil {
		return errProxyExchange
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, p.base.JoinPath(action).String(), bytes.NewReader(raw))
	if err != nil {
		return errProxyExchange
	}
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("Authorization", "Bearer "+p.token)
	response, err := p.http.Do(req)
	if err != nil {
		return errProxyExchange
	}
	defer response.Body.Close()
	if response.StatusCode != http.StatusOK {
		return errProxyExchange
	}
	data, err := io.ReadAll(io.LimitReader(response.Body, 8<<20+1))
	if err != nil || len(data) > 8<<20 || json.Unmarshal(data, result) != nil {
		return errProxyExchange
	}
	return nil
}

type proxyPoll struct {
	Work *executor.ProxyWork `json:"work"`
}

func (p *proxyPoller) poll(ctx context.Context) (*executor.ProxyWork, error) {
	var response proxyPoll
	err := p.post(ctx, "poll", map[string]any{"capabilities": dto.CompiledCapabilities()}, &response)
	return response.Work, err
}

func (p *proxyPoller) handle(ctx context.Context, work executor.ProxyWork) error {
	claim, err := work.Claim()
	if err != nil {
		return errProxyExchange
	}
	var result any
	if work.Operation == "probe" {
		if work.Body != "{}" {
			return errProxyExchange
		}
		result = map[string]any{"runner_id": work.RunnerID, "version": 1,
			"operations": []string{"prepare", "start", "receipt", "retire", "release-gate", "managed-route", "restart-volumes", "live-binding-v1", "disk-restore", "capture", "migration", "proxy-udp-v1"}}
	} else {
		result, err = p.executor.ExecuteProxyBoot(ctx, work, func(ctx context.Context, request executor.ProxyClaim) (bl.ProtectedBootAdmission, error) {
			var grant bl.ProtectedBootAdmission
			err := p.post(ctx, "authorize", request, &grant)
			return grant, err
		})
	}
	// Failure is deliberately opaque. Neither the work nor the error may be
	// echoed to logs, normal job results or the HTTP caller.
	if err != nil {
		result = nil
	}
	var ack struct {
		Accepted bool `json:"accepted"`
	}
	if p.post(ctx, "complete", map[string]any{"claim": claim, "result": result}, &ack) != nil || !ack.Accepted {
		return errProxyExchange
	}
	return nil
}

// The intake context stops new polls. Already admitted operations drain with
// the ordinary poller and never enter its job list or recovery scan.
func (p *proxyPoller) run(ctx, intake context.Context) {
	var active sync.WaitGroup
	defer active.Wait()
	slots := make(chan struct{}, 4)
	for intake.Err() == nil {
		select {
		case slots <- struct{}{}:
		case <-intake.Done():
			return
		}
		work, err := p.poll(intake)
		if err != nil || work == nil || intake.Err() != nil {
			<-slots
			delay := 100 * time.Millisecond
			if err != nil {
				delay = 3 * time.Second
			}
			select {
			case <-intake.Done():
				return
			case <-time.After(delay):
			}
			continue
		}
		active.Add(1)
		go func(w executor.ProxyWork) {
			defer active.Done()
			defer func() { <-slots }()
			_ = p.handle(ctx, w)
		}(*work)
	}
}
