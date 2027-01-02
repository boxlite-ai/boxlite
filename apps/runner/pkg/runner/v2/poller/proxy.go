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

	api "github.com/boxlite-ai/boxlite/libs/api-client-go"
	"github.com/boxlite-ai/runner/pkg/apiclient"
	bl "github.com/boxlite-ai/runner/pkg/boxlite"
)

var errProxyExchange = errors.New("V2 proxy exchange unavailable")

type proxyExecutor interface {
	ProxyWork(context.Context, bl.ProxyTicket, func(any, any) error) error
}

type proxyClient struct {
	base     *url.URL
	token    string
	http     *http.Client
	executor proxyExecutor
	slots    chan struct{}
	inflight sync.Map // bl.ProxyTicket -> struct{}
	active   sync.WaitGroup
}

func newProxyClient(client *api.APIClient, worker proxyExecutor) *proxyClient {
	endpoint, token := apiclient.ProxyChannel(client)
	if endpoint == nil || worker == nil {
		return nil
	}
	return &proxyClient{
		base: endpoint, token: token, executor: worker, slots: make(chan struct{}, 4),
		http: &http.Client{
			Timeout:       12 * time.Second,
			CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse },
		},
	}
}

func (p *proxyClient) post(ctx context.Context, body, result any) error {
	raw, err := json.Marshal(body)
	if err != nil {
		return errProxyExchange
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, p.base.String(), bytes.NewReader(raw))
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

// The optional extension carries identifiers only. A rejected ticket remains
// retryable at the API and must not block the ordinary jobs in this batch.
func (p *proxyClient) dispatch(ctx context.Context, value any) {
	fields, ok := value.(map[string]any)
	if !ok {
		return
	}
	var ticket bl.ProxyTicket
	ticket.Box, _ = fields["boxId"].(string)
	ticket.Runner, _ = fields["runnerId"].(string)
	ticket.Organization, _ = fields["organizationId"].(string)
	ticket.Attempt, _ = fields["attempt"].(string)
	if ticket.Box == "" || ticket.Runner == "" || ticket.Organization == "" || ticket.Attempt == "" {
		return
	}
	if _, duplicate := p.inflight.LoadOrStore(ticket, struct{}{}); duplicate {
		return
	}
	select {
	case p.slots <- struct{}{}:
	default:
		p.inflight.Delete(ticket)
		return
	}
	p.active.Go(func() {
		defer p.inflight.Delete(ticket)
		defer func() { <-p.slots }()
		_ = p.executor.ProxyWork(ctx, ticket, func(request, response any) error { return p.post(ctx, request, response) })
	})
}
