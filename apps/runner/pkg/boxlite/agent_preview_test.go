// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
package boxlite

import (
	"errors"
	"fmt"
	"slices"
	"strconv"
	"testing"
)

func TestAgentPreviewHistory(t *testing.T) {
	// 61 turns, with one reply on the opposite side of each native boundary.
	var rows []map[string]any
	for n := 61; n > 0; n-- {
		rows = append(rows, map[string]any{"type": "assistant", "text": strconv.Itoa(n)}, map[string]any{"type": "user", "id": fmt.Sprintf("msg_%d", n)})
	}
	read := func(cursor string) (*nativePage, error) {
		start, _ := strconv.Atoi(cursor)
		end := min(start+49, len(rows))
		p := &nativePage{Data: rows[start:end]}
		if end < len(rows) {
			p.Cursor.Next = strconv.Itoa(end)
		}
		return p, nil
	}
	token := ""
	want := 61
	for {
		v, err := openCodeHistory(HistoryQuery{Before: token, Limit: 25}, nil, read)
		if err != nil {
			t.Fatal(err)
		}
		p := v.(HistoryPage)
		for _, turn := range p.Turns {
			if turn.ID != fmt.Sprintf("msg_%d", want) || len(turn.Items) != 2 || turn.Items[1]["text"] != strconv.Itoa(want) {
				t.Fatalf("bad turn %d: %v", want, turn)
			}
			want--
		}
		if p.Next == "" {
			break
		}
		token = p.Next
	}
	if want != 0 {
		t.Fatal(want)
	}
	items, err := openCodeHistory(HistoryQuery{Turn: "msg_37", Limit: 25}, nil, read)
	if err != nil || items.(map[string]any)["items"].([]map[string]any)[1]["data"].(map[string]any)["text"] != "37" {
		t.Fatal(items, err)
	}
	slices.Reverse(rows)
	token = ""
	want = 1
	for {
		v, err := openCodeHistory(HistoryQuery{Before: token, Limit: 25, Ascending: true}, nil, read)
		if err != nil {
			t.Fatal(err)
		}
		p := v.(HistoryPage)
		for _, turn := range p.Turns {
			if turn.ID != fmt.Sprintf("msg_%d", want) || len(turn.Items) != 2 || turn.Items[1]["text"] != strconv.Itoa(want) {
				t.Fatal(turn)
			}
			want++
		}
		if p.Next == "" {
			break
		}
		token = p.Next
	}
	if want != 62 {
		t.Fatal(want)
	}
	slices.Reverse(rows)
	for _, q := range []HistoryQuery{{Turn: "msg_missing", Limit: 1}, {Before: "msg_missing", Limit: 1}} {
		if _, err := openCodeHistory(q, nil, read); !errors.Is(err, ErrMissingTurn) {
			t.Fatal(err)
		}
	}
}
func TestAgentPreviewRepeatedCursor(t *testing.T) {
	p := &nativePage{}
	p.Cursor.Next = "loop"
	if _, err := openCodeHistory(HistoryQuery{Limit: 1}, nil, func(string) (*nativePage, error) { return p, nil }); err == nil {
		t.Fatal("accepted repeated cursor")
	}
}
func TestAgentPreviewCodex(t *testing.T) {
	raw := []byte(`{"thread":{"id":"abc","turns":[{"id":"a","status":"completed","items":[]},{"id":"b","status":"inProgress","items":[{"type":"userMessage","content":[{"type":"text","text":"hi"}]},{"type":"commandExecution","command":"pwd"},{"type":"agentMessage","text":"ok"}]}]}}`)
	result, err := codexPage(raw, "abc", HistoryQuery{Limit: 1})
	if err != nil {
		t.Fatal(err)
	}
	p := result.(HistoryPage)
	if p.Next != "b" || p.Turns[0].Status != "running" || p.Turns[0].Items[0]["type"] != "user" || p.Turns[0].Items[1]["command"] != "pwd" {
		t.Fatal(p)
	}
	if _, err = codexPage(raw, "other", HistoryQuery{Limit: 1}); err == nil {
		t.Fatal("cross-thread response")
	}
}

func TestAgentPreviewItemPages(t *testing.T) {
	page := &nativePage{Data: []map[string]any{
		{"type": "idle", "outcome": "succeeded"},
		{"type": "assistant", "content": []any{map[string]any{"type": "tool"}, map[string]any{"type": "text", "text": "done"}}},
		{"id": "msg_1", "type": "user", "text": "pwd"},
	}}
	read := func(string) (*nativePage, error) { return page, nil }
	value, err := openCodeHistory(HistoryQuery{Limit: 1}, nil, read)
	if err != nil {
		t.Fatal(err)
	}
	turn := value.(HistoryPage).Turns[0]
	if turn.Status != "completed" || turn.Input["text"] != "pwd" {
		t.Fatal(turn)
	}
	for i, want := range []string{"user", "tool", "text", "idle"} {
		v, err := openCodeHistory(HistoryQuery{Turn: "msg_1", Limit: 1, Offset: i}, nil, read)
		if err != nil {
			t.Fatal(err)
		}
		p := v.(map[string]any)
		if p["items"].([]map[string]any)[0]["kind"] != want || (i < 3 && p["next_page_token"] != strconv.Itoa(i+1)) {
			t.Fatal(p)
		}
	}
}
