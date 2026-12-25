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
)

var errProxyExchange = errors.New("V2 proxy exchange unavailable")

type proxyExecutor interface {
	ProxyWork(context.Context, bl.ProxyTicket, func(any, any) error) error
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
	return &proxyPoller{base.JoinPath("runners", "proxy-work"), token, &http.Client{
		Timeout:       12 * time.Second,
		CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse },
	}, worker}
}

func (p *proxyPoller) post(ctx context.Context, body, result any) error {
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

// Poll after every transition. No wakeup or local queue is needed for
// retry after a lost response or a change of API replica.
func (p *proxyPoller) run(ctx, intake context.Context) {
	slots := make(chan struct{}, 4)
	var active sync.WaitGroup
	defer active.Wait()
	for intake.Err() == nil {
		select {
		case slots <- struct{}{}:
		case <-intake.Done():
			return
		}
		var response struct{ Ticket *bl.ProxyTicket }
		err := p.post(intake, map[string]string{"action": "poll", "capability": dto.OutboundProxyCapability}, &response)
		if err != nil || response.Ticket == nil || intake.Err() != nil {
			<-slots
			delay := time.Second
			if err != nil {
				delay = 5 * time.Second
			}
			select {
			case <-intake.Done():
				return
			case <-time.After(delay):
			}
			continue
		}
		active.Add(1)
		go func(ticket bl.ProxyTicket) {
			defer active.Done()
			defer func() { <-slots }()
			_ = p.executor.ProxyWork(ctx, ticket, func(request, response any) error { return p.post(ctx, request, response) })
		}(*response.Ticket)
	}
}
