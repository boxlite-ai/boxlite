package controllers

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"testing"

	sdkboxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/gin-gonic/gin"
)

func assertAttachRefusal(t *testing.T, response *http.Response, status int, code string) {
	t.Helper()
	if response == nil {
		t.Fatal("expected HTTP refusal")
	}
	defer response.Body.Close()
	if response.StatusCode != status {
		t.Errorf("expected HTTP %d, got %d", status, response.StatusCode)
	}
	if got := response.Header.Get("X-BoxLite-Error-Code"); got != code {
		t.Errorf("expected handshake code %q, got %q", code, got)
	}
	var body testErrorEnvelope
	if err := json.NewDecoder(response.Body).Decode(&body); err != nil {
		t.Fatalf("decode attach refusal: %v", err)
	}
	if body.Error.Code != code || body.Error.Type == "" || body.Error.Message == "" {
		t.Fatalf("expected error envelope with code %q, got %+v", code, body.Error)
	}
}

func dialRefusedAttach(t *testing.T, srv *httptest.Server) *http.Response {
	t.Helper()
	conn, response, err := dialAttach(t, srv, "execution")
	if err == nil {
		conn.Close()
		t.Fatal("expected handshake refusal")
	}
	return response
}

func TestAttachHandshakeErrorClassification(t *testing.T) {
	previous := resolveAttachExec
	defer func() { resolveAttachExec = previous }()
	for _, tc := range []struct {
		err    error
		status int
		code   string
	}{
		{boxlite.ErrExecNotFound, 404, "not_found"},
		{boxlite.ErrExecClosed, 404, "not_found"},
		{&sdkboxlite.Error{Code: sdkboxlite.ErrSessionReaped, Message: "session reaped"}, 410, "session_reaped"},
		{&sdkboxlite.Error{Code: sdkboxlite.ErrDatabase, Message: "sqlite busy"}, 503, "database_error"},
	} {
		t.Run(tc.err.Error(), func(t *testing.T) {
			resolveAttachExec = func(*gin.Context, string, string) (attachExec, error) { return nil, tc.err }
			srv := newAttachServer(t)
			defer srv.Close()
			assertAttachRefusal(t, dialRefusedAttach(t, srv), tc.status, tc.code)
		})
	}
}
