// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
package boxlite

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io"
	"net"
	"net/http"
	"regexp"
	"slices"
	"strings"
)

var previewSessionID = regexp.MustCompile("^ses_[a-zA-Z0-9_-]{1,100}$")
var previewMessageID = regexp.MustCompile("^msg_[a-zA-Z0-9_-]{1,100}$")

var ErrNotQueued = errors.New("turn is not queued")
var ErrInvalidSession = errors.New("invalid session or message ID")

// RenameSession sets the title of an OpenCode session.
func (c *Client) RenameSession(ctx context.Context, boxID, session, title string) error {
	service, err := c.openCodeSession(ctx, boxID, session)
	if err != nil {
		return err
	}
	defer service.close()
	return service.patch(ctx, "", map[string]string{"title": title})
}

// PromoteTurn hands a queued OpenCode message to the running turn.
func (c *Client) PromoteTurn(ctx context.Context, boxID, session, message string) error {
	if !previewMessageID.MatchString(message) {
		return ErrInvalidSession
	}
	service, err := c.openCodeSession(ctx, boxID, session)
	if err != nil {
		return err
	}
	defer service.close()
	return service.promote(ctx, message)
}

// RemoveQueuedTurn takes back an OpenCode message that still waits. It returns
// ErrNotQueued for one that started, and never stops a turn.
func (c *Client) RemoveQueuedTurn(ctx context.Context, boxID, session, message string) error {
	if !previewMessageID.MatchString(message) {
		return ErrInvalidSession
	}
	service, err := c.openCodeSession(ctx, boxID, session)
	if err != nil {
		return err
	}
	defer service.close()
	return service.remove(ctx, message)
}

// openCodeSession is one session of the OpenCode service in a Box, reached
// through a private guest tunnel. It never follows guest redirects or returns
// service credentials, headers or error pages.
type openCodeSession struct {
	transport *http.Transport
	base      string
	password  string
}

func (c *Client) openCodeSession(ctx context.Context, boxID, session string) (*openCodeSession, error) {
	if !previewSessionID.MatchString(session) {
		return nil, ErrInvalidSession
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
	dial := func(ctx context.Context, _, _ string) (net.Conn, error) { return c.DialGuestPort(ctx, boxID, 47096) }
	return &openCodeSession{
		transport: &http.Transport{DialContext: dial, MaxResponseHeaderBytes: 65536},
		base:      "http://127.0.0.1:47096/api/session/" + session,
		password:  strings.TrimSpace(secret.Stdout),
	}, nil
}

func (s *openCodeSession) close() { s.transport.CloseIdleConnections() }

func (s *openCodeSession) call(ctx context.Context, method, path string, body []byte) ([]byte, error) {
	req, err := http.NewRequestWithContext(ctx, method, s.base+path, bytes.NewReader(body))
	if err != nil {
		return nil, err
	}
	req.SetBasicAuth("opencode", s.password)
	req.Header.Set("Content-Type", "application/json")
	res, err := s.transport.RoundTrip(req)
	if err != nil {
		return nil, err
	}
	defer res.Body.Close()
	if res.StatusCode < 200 || res.StatusCode >= 300 {
		return nil, errors.New("OpenCode refused operation")
	}
	raw, err := io.ReadAll(io.LimitReader(res.Body, (16<<20)+1))
	if err != nil || len(raw) > 16<<20 {
		return nil, errors.New("invalid OpenCode response")
	}
	return raw, nil
}

func (s *openCodeSession) patch(ctx context.Context, path string, fields map[string]string) error {
	body, err := json.Marshal(fields)
	if err != nil {
		return err
	}
	_, err = s.call(ctx, http.MethodPatch, path, body)
	return err
}

func (s *openCodeSession) promote(ctx context.Context, message string) error {
	queued, err := s.lists(ctx, "/inbox", message)
	if err != nil {
		return err
	}
	if !queued {
		return ErrNotQueued
	}
	return s.patch(ctx, "/inbox/"+message, map[string]string{"delivery": "steer"})
}

func (s *openCodeSession) remove(ctx context.Context, message string) error {
	queued, err := s.lists(ctx, "/inbox", message)
	if err != nil {
		return err
	}
	if !queued {
		return ErrNotQueued
	}
	if _, err := s.call(ctx, http.MethodDelete, "/inbox/"+message, nil); err != nil {
		return err
	}
	// OpenCode reports success also when the message started first. It is then
	// among the newest in the history.
	started, err := s.lists(ctx, "/message?order=desc&limit=50", message)
	if err != nil {
		return err
	}
	if started {
		return ErrNotQueued
	}
	return nil
}

// lists reports whether the list at path holds the message.
func (s *openCodeSession) lists(ctx context.Context, path, message string) (bool, error) {
	raw, err := s.call(ctx, http.MethodGet, path, nil)
	if err != nil {
		return false, err
	}
	var list struct{ Data []struct{ ID string } }
	if json.Unmarshal(raw, &list) != nil || list.Data == nil {
		return false, errors.New("invalid OpenCode response")
	}
	return slices.ContainsFunc(list.Data, func(entry struct{ ID string }) bool { return entry.ID == message }), nil
}
