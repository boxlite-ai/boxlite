// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
package boxlite

import (
	"context"
	"encoding/json"
	"errors"
	"slices"
	"strings"
	"testing"
)

func TestAgentPreviewRejectsInvalidNativeIdentifiers(t *testing.T) {
	for _, tc := range []struct{ session, promote string }{
		{"ses_../other", ""}, {"ses_" + strings.Repeat("x", 101), ""}, {"ses_valid", "msg_a?other"}, {"ses_valid", "ses_other"},
	} {
		_, err := new(Client).ConsoleHistory(context.Background(), "box", tc.session, HistoryQuery{Promote: tc.promote})
		if !errors.Is(err, ErrInvalidHistory) {
			t.Errorf("%+v: %v", tc, err)
		}
	}
}

func TestAgentPreviewNativeFailures(t *testing.T) {
	for _, asc := range []bool{true, false} {
		page := &nativePage{Data: []map[string]any{{"type": "user", "id": "bad"}}}
		if _, err := openCodeHistory(HistoryQuery{Limit: 1, Ascending: asc}, nil, func(string) (*nativePage, error) { return page, nil }); err == nil {
			t.Error("invalid user message accepted")
		}
	}
	page := &nativePage{}
	page.Cursor.Next = strings.Repeat("x", 4097)
	if _, err := openCodeHistory(HistoryQuery{Limit: 1}, nil, func(string) (*nativePage, error) { return page, nil }); err == nil {
		t.Error("oversized cursor accepted")
	}
	page.Cursor.Next = "more"
	_, err := openCodeHistory(HistoryQuery{Limit: 1}, nil, func(cursor string) (*nativePage, error) {
		if cursor == "" {
			return page, nil
		}
		return nil, context.Canceled
	})
	if !errors.Is(err, context.Canceled) {
		t.Fatal(err)
	}
}

func TestAgentPreviewOpenCodeOutcomes(t *testing.T) {
	for outcome, want := range map[string]string{"failed": "failed", "interrupted": "cancelled", "future": "unknown"} {
		page := &nativePage{Data: []map[string]any{{"type": "idle", "outcome": outcome}, {"type": "user", "id": "msg_a"}}}
		page.Cursor.Next = "older"
		v, err := openCodeHistory(HistoryQuery{Limit: 1, StatusOnly: true}, nil, func(cursor string) (*nativePage, error) {
			if cursor != "" {
				t.Fatal("status read older history")
			}
			return page, nil
		})
		if err != nil || v.(HistoryPage).Turns[0].Status != want {
			t.Fatalf("%s: %v %v", outcome, v, err)
		}
	}
}

// OpenCode 2.2.2 writes no idle marker after the user declines a tool call.
func TestAgentPreviewDeclinedToolCall(t *testing.T) {
	user := map[string]any{"type": "user", "id": "msg_a"}
	next := map[string]any{"type": "user", "id": "msg_b"}
	synthetic := map[string]any{"type": "synthetic"}
	step := func(message, completed string, siblings ...string) map[string]any {
		raw := `{"type":"assistant","finish":"error","error":{"type":"aborted","message":"Step interrupted"},"time":{"created":1` + completed + `},
			"content":[{"type":"text","text":"let me try"},{"type":"tool","executed":false,"state":{"status":"error","error":{"type":"aborted","message":"` + message + `"}}}` + strings.Join(siblings, "") + `]}`
		var m map[string]any
		if err := json.Unmarshal([]byte(raw), &m); err != nil {
			t.Fatal(err)
		}
		return m
	}
	declined := step("The user declined this tool call", `,"completed":2`)
	for name, tc := range map[string]struct {
		want string
		rows []map[string]any
	}{
		"declined":              {"cancelled", []map[string]any{user, declined}},
		"declined, next prompt": {"cancelled", []map[string]any{user, declined, next}},
		"not completed":         {"unknown", []map[string]any{user, step("The user declined this tool call", "")}},
		"malformed completion":  {"unknown", []map[string]any{user, step("The user declined this tool call", `,"completed":false`)}},
		"shutdown":              {"unknown", []map[string]any{user, step("Interaction cancelled because the location shut down", `,"completed":2`)}},
		"unsettled sibling":     {"unknown", []map[string]any{user, step("The user declined this tool call", `,"completed":2`, `,{"type":"tool","state":{"status":"running"}}`)}},
		"resuming":              {"unknown", []map[string]any{user, declined, synthetic}},
		"later step":            {"unknown", []map[string]any{user, declined, {"type": "assistant"}}},
		"resumed and done":      {"completed", []map[string]any{user, declined, synthetic, {"type": "assistant"}, {"type": "idle", "outcome": "succeeded"}}},
		"explicit failure":      {"failed", []map[string]any{user, declined, {"type": "idle", "outcome": "failed"}}},
	} {
		for _, ascending := range []bool{true, false} {
			rows := slices.Clone(tc.rows)
			if !ascending {
				slices.Reverse(rows)
			}
			v, err := openCodeHistory(HistoryQuery{Limit: 5, Ascending: ascending}, nil, func(string) (*nativePage, error) {
				return &nativePage{Data: rows}, nil
			})
			if err != nil {
				t.Fatal(err)
			}
			turns := v.(HistoryPage).Turns
			i := slices.IndexFunc(turns, func(turn HistoryTurn) bool { return turn.ID == "msg_a" })
			if i < 0 {
				t.Fatalf("%s, ascending %v: the turn is missing", name, ascending)
			}
			if turns[i].Status != tc.want {
				t.Errorf("%s, ascending %v: got %s, want %s", name, ascending, turns[i].Status, tc.want)
			}
		}
	}
}

func TestAgentPreviewCodexItemsAndCursor(t *testing.T) {
	raw := []byte(`{"thread":{"id":"a","turns":[{"id":"first","status":"interrupted","items":[{"type":"userMessage","content":[{"text":"one"},{"type":"image"},{"text":"two"}]},{"text":"untyped"},{"type":"agentMessage","text":"ok"}]},{"id":"second","status":"newState","items":[]}]}}`)
	v, err := codexPage(raw, "a", HistoryQuery{Ascending: true, Limit: 1})
	if err != nil {
		t.Fatal(err)
	}
	page := v.(HistoryPage)
	if page.Next != "first" || page.Turns[0].Status != "cancelled" || page.Turns[0].Input["text"] != "one\ntwo" {
		t.Fatal(page)
	}
	v, err = codexPage(raw, "a", HistoryQuery{Ascending: true, Before: page.Next, Limit: 1})
	if err != nil || v.(HistoryPage).Turns[0].Status != "unknown" || v.(HistoryPage).Next != "" {
		t.Fatal(v, err)
	}
	q := HistoryQuery{Turn: "first", ReverseItems: true, Limit: 2}
	v, err = codexPage(raw, "a", q)
	if err != nil {
		t.Fatal(err)
	}
	items := v.(map[string]any)["items"].([]map[string]any)
	if items[0]["kind"] != "assistant" || items[1]["kind"] != "message" || v.(map[string]any)["next_page_token"] != "2" {
		t.Fatal(v)
	}
	q.Offset = 4
	if _, err = codexPage(raw, "a", q); !errors.Is(err, ErrMissingTurn) {
		t.Fatal(err)
	}
	for _, bad := range []string{"{", `{"thread":{"id":"a"}}`, `{"thread":{"id":"a","turns":[{"id":""}]}}`} {
		if _, err := codexPage([]byte(bad), "a", q); err == nil {
			t.Fatalf("accepted %s", bad)
		}
	}
}
