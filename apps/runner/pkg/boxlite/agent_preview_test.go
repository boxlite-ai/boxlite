// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
package boxlite

import (
	"context"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
)

func TestAgentPreviewRejectsInvalidNativeIdentifiers(t *testing.T) {
	ctx, client := context.Background(), new(Client)
	for _, session := range []string{"ses_../other", "ses_" + strings.Repeat("x", 101), "codex_12345678-1234-4123-8123-123456789abc"} {
		if err := client.RenameSession(ctx, "box", session, "title"); !errors.Is(err, ErrInvalidSession) {
			t.Errorf("rename %s: %v", session, err)
		}
		if err := client.PromoteTurn(ctx, "box", session, "msg_a"); !errors.Is(err, ErrInvalidSession) {
			t.Errorf("promote in %s: %v", session, err)
		}
	}
	for _, message := range []string{"msg_a?other", "ses_other"} {
		if err := client.PromoteTurn(ctx, "box", "ses_valid", message); !errors.Is(err, ErrInvalidSession) {
			t.Errorf("promote %s: %v", message, err)
		}
	}
}

func TestAgentPreviewChangesOnlyTheNamedSession(t *testing.T) {
	inbox := `{"data":[{"id":"msg_a","type":"user"},{"id":"msg_b"}]}`
	var changes []string
	service := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if user, password, ok := r.BasicAuth(); !ok || user != "opencode" || password != "secret" {
			w.WriteHeader(http.StatusUnauthorized)
			return
		}
		if r.Method == http.MethodGet && r.URL.Path == "/api/session/ses_1/inbox" {
			_, _ = io.WriteString(w, inbox)
			return
		}
		body, _ := io.ReadAll(r.Body)
		changes = append(changes, r.Method+" "+r.URL.Path+" "+string(body))
	}))
	defer service.Close()
	session := &openCodeSession{transport: &http.Transport{}, base: service.URL + "/api/session/ses_1", password: "secret"}
	defer session.close()
	ctx := context.Background()

	if err := session.patch(ctx, "", map[string]string{"title": "demo"}); err != nil {
		t.Fatal(err)
	}
	if err := session.promote(ctx, "msg_b"); err != nil {
		t.Fatal(err)
	}
	if err := session.promote(ctx, "msg_c"); !errors.Is(err, ErrNotQueued) {
		t.Fatalf("promoted a message that is not queued: %v", err)
	}
	want := `PATCH /api/session/ses_1 {"title":"demo"}` + "\n" + `PATCH /api/session/ses_1/inbox/msg_b {"delivery":"steer"}`
	if got := strings.Join(changes, "\n"); got != want {
		t.Fatalf("got %s, want %s", got, want)
	}

	inbox = `{}`
	if err := session.promote(ctx, "msg_b"); err == nil || errors.Is(err, ErrNotQueued) {
		t.Fatalf("read a malformed inbox: %v", err)
	}
	session.password = "wrong"
	if err := session.patch(ctx, "", map[string]string{"title": "demo"}); err == nil {
		t.Fatal("reported a refused change as done")
	}
}
