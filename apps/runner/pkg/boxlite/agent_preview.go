// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
package boxlite

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"net"
	"net/http"
	"regexp"
	"strings"
)

var previewSessionID = regexp.MustCompile("^ses_[a-zA-Z0-9_-]{1,100}$")
var previewMessageID = regexp.MustCompile("^msg_[a-zA-Z0-9_-]{1,100}$")

// The preview uses a private guest tunnel. Never follow guest redirects or
// return service credentials, headers or error pages to the browser.
func (c *Client) OpenCodePreview(ctx context.Context, boxID, session, promote string) (map[string]any, error) {
	if !previewSessionID.MatchString(session) || (promote != "" && !previewMessageID.MatchString(promote)) {
		return nil, errors.New("invalid OpenCode ID")
	}
	box, err := c.runningBox(ctx, boxID)
	if err != nil {
		return nil, err
	}
	secret, err := box.Exec(ctx, "sh", "-c", `if [ -x /opt/boxlite/agents/opencode/opencode ]; then export PATH=/opt/boxlite/agents/opencode:$PATH; fi
opencode service get password`)
	if err != nil || secret.ExitCode != 0 || strings.TrimSpace(secret.Stdout) == "" {
		return nil, errors.New("OpenCode service unavailable")
	}
	transport := &http.Transport{DialContext: func(ctx context.Context, _, _ string) (net.Conn, error) { return c.DialGuestPort(ctx, boxID, 47096) }, MaxResponseHeaderBytes: 65536}
	defer transport.CloseIdleConnections()
	call := func(path string, update bool) ([]map[string]any, error) {
		method := http.MethodGet
		var body io.Reader
		if update {
			method = http.MethodPatch
			body = strings.NewReader(`{"delivery":"steer"}`)
		}
		req, err := http.NewRequestWithContext(ctx, method, "http://127.0.0.1:47096/api/session/"+session+path, body)
		if err != nil {
			return nil, err
		}
		req.SetBasicAuth("opencode", strings.TrimSpace(secret.Stdout))
		req.Header.Set("Content-Type", "application/json")
		res, err := transport.RoundTrip(req)
		if err != nil {
			return nil, err
		}
		defer res.Body.Close()
		if res.StatusCode < 200 || res.StatusCode >= 300 {
			return nil, errors.New("OpenCode refused operation")
		}
		if update {
			return nil, nil
		}
		var result struct {
			Data []map[string]any `json:"data"`
		}
		raw, err := io.ReadAll(io.LimitReader(res.Body, (16<<20)+1))
		if err != nil || len(raw) > 16<<20 || json.Unmarshal(raw, &result) != nil || result.Data == nil {
			return nil, errors.New("invalid OpenCode response")
		}
		return result.Data, nil
	}
	queue, err := call("/inbox", false)
	if err != nil {
		return nil, err
	}
	if promote != "" {
		for _, item := range queue {
			if item["id"] == promote {
				_, err = call("/inbox/"+promote, true)
				return map[string]any{"id": promote, "status": "accepted"}, err
			}
		}
		return nil, ErrNotQueued
	}
	messages, err := call("/message?order=desc&limit=50", false)
	if err != nil {
		return nil, err
	}
	return map[string]any{"messages": messages, "queue": queue}, nil
}

var ErrNotQueued = errors.New("turn is not queued")
