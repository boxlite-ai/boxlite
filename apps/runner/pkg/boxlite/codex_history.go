// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
package boxlite

import (
	"context"
	"encoding/json"
	"errors"
	"net"
	"net/http"
	"regexp"
	"slices"
	"strings"
	"time"

	"github.com/gorilla/websocket"
)

var serviceToken = regexp.MustCompile("^[0-9a-fA-F]{64}$")

// Read without resuming a thread or holding a long-lived SDK subscription.
func (c *Client) codexHistory(ctx context.Context, boxID, session string, q HistoryQuery) (any, error) {
	box, err := c.runningBox(ctx, boxID)
	if err != nil {
		return nil, err
	}
	result, err := box.Exec(ctx, "sh", "-c", `cat "${CODEX_HOME:-${HOME:?missing HOME}/.codex}/boxlite.token"`)
	if err != nil || result.ExitCode != 0 || !serviceToken.MatchString(strings.TrimSpace(result.Stdout)) {
		return nil, errors.New("Codex unavailable")
	}
	dial := websocket.Dialer{NetDialContext: func(ctx context.Context, _, _ string) (net.Conn, error) { return c.DialGuestPort(ctx, boxID, 47098) }, HandshakeTimeout: 5 * time.Second}
	ws, _, err := dial.DialContext(ctx, "ws://127.0.0.1:47098/", http.Header{"Authorization": {"Bearer " + strings.TrimSpace(result.Stdout)}})
	if err != nil {
		return nil, err
	}
	defer ws.Close()
	stop := context.AfterFunc(ctx, func() { ws.Close() })
	defer stop()
	ws.SetReadLimit(64 << 20)
	rpc := func(id int, method string, params any) (json.RawMessage, error) {
		if err := ws.WriteJSON(map[string]any{"id": id, "method": method, "params": params}); err != nil {
			return nil, err
		}
		for {
			var frame struct {
				ID     int
				Result json.RawMessage
				Error  json.RawMessage
			}
			if err := ws.ReadJSON(&frame); err != nil {
				return nil, err
			}
			if frame.ID != id {
				continue
			}
			if len(frame.Error) > 0 || len(frame.Result) == 0 {
				return nil, errors.New("Codex refused read")
			}
			return frame.Result, nil
		}
	}
	if _, err = rpc(1, "initialize", map[string]any{"clientInfo": map[string]string{"name": "boxlite", "title": "BoxLite", "version": "1"}}); err != nil {
		return nil, err
	}
	if err = ws.WriteJSON(map[string]string{"method": "initialized"}); err != nil {
		return nil, err
	}
	thread := strings.TrimPrefix(session, "codex_")
	raw, err := rpc(2, "thread/read", map[string]any{"threadId": thread, "includeTurns": true})
	if err != nil {
		return nil, err
	}
	return codexPage(raw, thread, q)
}
func codexPage(raw []byte, thread string, q HistoryQuery) (any, error) {
	var reply struct {
		Thread struct {
			ID    string
			Turns []HistoryTurn
		}
	}
	if json.Unmarshal(raw, &reply) != nil || reply.Thread.ID != thread || reply.Thread.Turns == nil {
		return nil, errors.New("invalid Codex history")
	}
	w := historyWindow{q, HistoryPage{Turns: []HistoryTurn{}, Queue: []map[string]any{}}}
	if q.Ascending {
		slices.Reverse(reply.Thread.Turns)
	}
	for i := len(reply.Thread.Turns) - 1; i >= 0; i-- {
		t := reply.Thread.Turns[i]
		if t.ID == "" {
			return nil, errors.New("invalid Codex turn")
		}
		switch t.Status {
		case "inProgress":
			t.Status = "running"
		case "interrupted":
			t.Status = "cancelled"
		case "completed", "failed":
		default:
			t.Status = "unknown"
		}
		for _, item := range t.Items {
			switch item["type"] {
			case "userMessage":
				item["type"] = "user"
			case "agentMessage":
				item["type"] = "assistant"
			}
		}
		if w.add(t) {
			break
		}
	}
	return w.result()
}
