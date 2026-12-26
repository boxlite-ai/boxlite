// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
package boxlite

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"net"
	"net/http"
	"net/url"
	"regexp"
	"slices"
	"strconv"
	"strings"
)

var previewSessionID = regexp.MustCompile("^ses_[a-zA-Z0-9_-]{1,100}$")
var previewMessageID = regexp.MustCompile("^msg_[a-zA-Z0-9_-]{1,100}$")

// The preview uses a private guest tunnel. Never follow guest redirects or
// return service credentials, headers or error pages to the browser.
func (c *Client) ConsoleHistory(ctx context.Context, boxID, session string, q HistoryQuery) (any, error) {
	if IsCodexAgent(session) && q.Title == "" && q.Promote == "" {
		return c.codexHistory(ctx, boxID, session, q)
	}
	if !previewSessionID.MatchString(session) || (q.Promote != "" && !previewMessageID.MatchString(q.Promote)) {
		return nil, ErrInvalidHistory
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
	call := func(path string, patch map[string]string) (*nativePage, error) {
		method := http.MethodGet
		var body io.Reader
		if patch != nil {
			method = http.MethodPatch
			raw, _ := json.Marshal(patch)
			body = strings.NewReader(string(raw))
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
		if patch != nil {
			return nil, nil
		}
		var result nativePage
		raw, err := io.ReadAll(io.LimitReader(res.Body, (16<<20)+1))
		if err != nil || len(raw) > 16<<20 || json.Unmarshal(raw, &result) != nil || result.Data == nil {
			return nil, errors.New("invalid OpenCode response")
		}
		return &result, nil
	}
	if q.Title != "" {
		_, err := call("", map[string]string{"title": q.Title})
		return map[string]string{"title": q.Title}, err
	}
	queue, err := call("/inbox", nil)
	if err != nil {
		return nil, err
	}
	if q.Promote != "" {
		for _, item := range queue.Data {
			if item["id"] == q.Promote {
				_, err = call("/inbox/"+q.Promote, map[string]string{"delivery": "steer"})
				return map[string]string{"id": q.Promote, "status": "accepted"}, err
			}
		}
		return nil, ErrNotQueued
	}
	return openCodeHistory(q, queue.Data, func(cursor string) (*nativePage, error) {
		path := "/message?order=desc&limit=50"
		if q.Ascending {
			path = "/message?order=asc&limit=50"
		}
		if cursor != "" {
			path = "/message?limit=50&cursor=" + url.QueryEscape(cursor)
		}
		return call(path, nil)
	})
}

var ErrNotQueued = errors.New("turn is not queued")
var ErrInvalidHistory = errors.New("invalid history query")
var ErrMissingTurn = errors.New("turn or page not found")

type HistoryQuery struct {
	Title, Promote, Turn, Before        string
	Limit, Offset                       int
	Ascending, StatusOnly, ReverseItems bool
}
type nativePage struct {
	Data   []map[string]any
	Cursor struct{ Next string }
}
type HistoryTurn struct {
	ID     string            `json:"id"`
	Input  map[string]string `json:"input"`
	Status string            `json:"status,omitempty"`
	Items  []map[string]any  `json:"items"`
}
type HistoryPage struct {
	Turns []HistoryTurn    `json:"items"`
	Queue []map[string]any `json:"queue"`
	Next  string           `json:"next_page_token,omitempty"`
}

// Anchoring pages to a user message keeps a newly arriving reply from
// moving the page boundary. Only retain the requested window.
type historyWindow struct {
	HistoryQuery
	HistoryPage
}

func (w *historyWindow) add(t HistoryTurn) bool {
	if w.Before != "" {
		if t.ID == w.Before {
			w.Before = ""
		}
		return false
	}
	if w.Turn != "" && w.Turn != t.ID {
		return false
	}
	if len(w.Turns) == w.Limit {
		w.Next = w.Turns[len(w.Turns)-1].ID
		return true
	}
	if t.Status == "" {
		t.Status = openCodeStatus(t.Items)
	}
	t.Input = map[string]string{"text": inputText(t.Items)}
	w.Turns = append(w.Turns, t)
	return w.Turn != "" || w.StatusOnly
}

// openCodeStatus reads a turn's outcome from its messages, oldest first. The
// first idle marker decides. OpenCode 2.2.2 writes none when a declined tool
// call ends the turn, so without one the last step decides, unless a synthetic
// message shows that a restart resumed the turn.
func openCodeStatus(items []map[string]any) string {
	declined := false
	for _, m := range items {
		switch m["type"] {
		case "assistant":
			declined = isDeclinedStep(m)
		case "synthetic":
			declined = false
		case "idle":
			switch m["outcome"] {
			case "succeeded":
				return "completed"
			case "failed":
				return "failed"
			case "interrupted":
				return "cancelled"
			}
			return "unknown"
		}
	}
	if declined {
		return "cancelled"
	}
	return "unknown"
}

// isDeclinedStep applies the rule of is_declined in
// src/boxlite/src/agents/opencode/history.rs. Keep both in step.
func isDeclinedStep(step map[string]any) bool {
	failure, _ := step["error"].(map[string]any)
	times, _ := step["time"].(map[string]any)
	_, completed := times["completed"].(float64)
	if step["finish"] != "error" || failure["type"] != "aborted" || !completed {
		return false
	}
	declined := false
	parts, _ := step["content"].([]any)
	for _, part := range parts {
		tool, _ := part.(map[string]any)
		if tool["type"] != "tool" {
			continue
		}
		state, _ := tool["state"].(map[string]any)
		if state["status"] == "streaming" || state["status"] == "running" {
			return false
		}
		reason, _ := state["error"].(map[string]any)
		if tool["executed"] == false && state["status"] == "error" && reason["type"] == "aborted" &&
			reason["message"] == "The user declined this tool call" {
			declined = true
		}
	}
	return declined
}

func (w *historyWindow) result() (any, error) {
	if w.Before != "" {
		return nil, ErrMissingTurn
	}
	if w.Turn != "" {
		if len(w.Turns) == 0 {
			return nil, ErrMissingTurn
		}
		return w.itemPage(w.Turns[0].Items)
	}
	return w.HistoryPage, nil
}

func inputText(items []map[string]any) string {
	for _, m := range items {
		if m["type"] != "user" {
			continue
		}
		if text, ok := m["text"].(string); ok {
			return text
		}
		parts, _ := m["content"].([]any)
		var texts []string
		for _, part := range parts {
			p, _ := part.(map[string]any)
			if text, ok := p["text"].(string); ok {
				texts = append(texts, text)
			}
		}
		return strings.Join(texts, "\n")
	}
	return ""
}

func (w *historyWindow) itemPage(messages []map[string]any) (any, error) {
	events := []map[string]any{}
	emit := func(data map[string]any) {
		kind, _ := data["type"].(string)
		if kind == "" {
			kind = "message"
		}
		events = append(events, map[string]any{"turn_id": w.Turn, "kind": kind, "data": data})
	}
	for _, m := range messages {
		if parts, ok := m["content"].([]any); ok && m["type"] == "assistant" && len(parts) > 0 {
			for _, part := range parts {
				if p, ok := part.(map[string]any); ok {
					emit(p)
				}
			}
		} else {
			emit(m)
		}
	}
	if w.ReverseItems {
		slices.Reverse(events)
	}
	if w.Offset > len(events) {
		return nil, ErrMissingTurn
	}
	end := min(w.Offset+w.Limit, len(events))
	result := map[string]any{"turn_id": w.Turn, "items": events[w.Offset:end]}
	if end < len(events) {
		result["next_page_token"] = strconv.Itoa(end)
	}
	return result, nil
}

func openCodeHistory(q HistoryQuery, queue []map[string]any, read func(string) (*nativePage, error)) (any, error) {
	w := historyWindow{q, HistoryPage{Turns: []HistoryTurn{}, Queue: queue}}
	var items []map[string]any
	var current string
	seen := map[string]bool{}
	cursor := ""
	for {
		page, err := read(cursor)
		if err != nil {
			return nil, err
		}
		for _, m := range page.Data {
			if q.Ascending {
				if m["type"] == "user" {
					if current != "" && w.add(HistoryTurn{ID: current, Items: items}) {
						return w.result()
					}
					current, _ = m["id"].(string)
					if !previewMessageID.MatchString(current) {
						return nil, errors.New("invalid native turn")
					}
					items = nil
				}
				if current != "" {
					items = append(items, m)
				}
				continue
			}
			items = append(items, m)
			if m["type"] != "user" {
				continue
			}
			id, _ := m["id"].(string)
			if !previewMessageID.MatchString(id) {
				return nil, errors.New("invalid native turn")
			}
			slices.Reverse(items)
			if w.add(HistoryTurn{ID: id, Items: items}) {
				return w.result()
			}
			items = nil
		}
		cursor = page.Cursor.Next
		if cursor == "" {
			if current != "" {
				w.add(HistoryTurn{ID: current, Items: items})
			}
			return w.result()
		}
		if seen[cursor] || len(cursor) > 4096 {
			return nil, errors.New("invalid history cursor")
		}
		seen[cursor] = true
	}
}
