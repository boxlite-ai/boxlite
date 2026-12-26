// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package controllers

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"
	"unicode/utf8"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/containerd/errdefs"
	"github.com/gin-gonic/gin"
	sloggin "github.com/samber/slog-gin"
)

func TestFileUploadAppendRejectsInvalidOffsetBeforeReadingBody(t *testing.T) {
	gin.SetMode(gin.TestMode)
	sessions := NewFileUploadSessions(t.Context(), nil)
	for _, offset := range []string{"", "-1", "next", "18446744073709551616"} {
		t.Run(offset, func(t *testing.T) {
			response := httptest.NewRecorder()
			ctx, _ := gin.CreateTestContext(response)
			ctx.Request = httptest.NewRequest(http.MethodPatch, "/v1/boxes/box/file-uploads/upload", strings.NewReader("chunk"))
			ctx.Request.Body = unreadUploadChunk{t: t}
			ctx.Request.Header.Set("Content-Type", "application/octet-stream")
			if offset != "" {
				ctx.Request.Header.Set("Upload-Offset", offset)
			}
			sessions.append(ctx)
			if response.Code != http.StatusBadRequest {
				t.Fatalf("status = %d, want 400: %s", response.Code, response.Body.String())
			}
		})
	}
}

type unreadUploadChunk struct {
	t *testing.T
}

func (body unreadUploadChunk) Read([]byte) (int, error) {
	body.t.Fatal("request body was read before the upload offset was validated")
	return 0, nil
}

func (unreadUploadChunk) Close() error { return nil }

const testUploadPath = "/v1/boxes/box/file-uploads/upload"

func uploadRouteFixture(t *testing.T, copyIn func(context.Context, io.Reader) error, middleware ...gin.HandlerFunc) (*gin.Engine, *fileUploadSession) {
	t.Helper()
	gin.SetMode(gin.TestMode)
	sessions := NewFileUploadSessions(t.Context(), nil)
	session := newFileUploadSession(t.Context(), uploadOwner{organization: "org", principal: "user", box: "box"}, copyIn)
	sessions.mu.Lock()
	sessions.uploads["upload"] = session
	sessions.mu.Unlock()
	router := gin.New()
	router.Use(middleware...)
	sessions.Register(router.Group("/v1/boxes"))
	return router, session
}

func newUploadTestRequest(method, suffix, body string) *http.Request {
	req := httptest.NewRequest(method, testUploadPath+suffix, strings.NewReader(body))
	req.Header.Set(uploadOrganizationHeader, "org")
	req.Header.Set(uploadPrincipalHeader, "user")
	req.Header.Set("Content-Type", "application/json")
	if method == http.MethodPatch {
		req.Header.Set("Content-Type", "application/octet-stream")
		req.Header.Set(uploadOffsetHeader, "0")
	}
	return req
}

func newUploadCreateRequest(org, principal, box, body string) *http.Request {
	req := httptest.NewRequest(http.MethodPost, "/v1/boxes/"+box+"/file-uploads", strings.NewReader(body))
	req.Header.Set(uploadOrganizationHeader, org)
	req.Header.Set(uploadPrincipalHeader, principal)
	req.Header.Set("Content-Type", "application/json")
	return req
}

func uploadTestResponse(router *gin.Engine, req *http.Request) *httptest.ResponseRecorder {
	res := httptest.NewRecorder()
	router.ServeHTTP(res, req)
	return res
}

func requireUploadStatus(t *testing.T, router *gin.Engine, state, code string) {
	t.Helper()
	res := uploadTestResponse(router, newUploadTestRequest(http.MethodGet, "", ""))
	var data struct {
		Offset uint64 `json:"next_offset"`
		State  string
		Error  struct{ Code string }
	}
	if err := json.Unmarshal(res.Body.Bytes(), &data); err != nil {
		t.Fatal(err)
	}
	if res.Code != http.StatusOK || data.Offset != 0 || data.State != state || data.Error.Code != code {
		t.Fatalf("unexpected status: %d %s", res.Code, res.Body)
	}
}

func TestFileUploadAppendRejectsMultipleContentEncodings(t *testing.T) {
	router, _ := uploadRouteFixture(t, nil)
	req := newUploadTestRequest(http.MethodPatch, "", "chunk")
	req.Body = unreadUploadChunk{t: t}
	req.Header.Add("Content-Encoding", "identity")
	req.Header.Add("Content-Encoding", "gzip")
	response := uploadTestResponse(router, req)
	if response.Code != http.StatusUnsupportedMediaType {
		t.Fatalf("status = %d, want 415: %s", response.Code, response.Body.String())
	}
	requireUploadStatus(t, router, "receiving", "")
}

func TestFileUploadAppendRejectsMalformedMediaParameters(t *testing.T) {
	router, _ := uploadRouteFixture(t, nil)
	request := newUploadTestRequest(http.MethodPatch, "", "chunk")
	request.Header.Set("Content-Type", "application/octet-stream; broken")
	request.Body = unreadUploadChunk{t: t}
	response := uploadTestResponse(router, request)
	if response.Code != http.StatusUnsupportedMediaType {
		t.Fatalf("malformed media type: got %d %s", response.Code, response.Body)
	}
	requireUploadStatus(t, router, "receiving", "")
}

func TestFileUploadSessionCompletesOneOrderedStream(t *testing.T) {
	gin.SetMode(gin.TestMode)
	copied := make(chan string, 1)
	sessions := NewFileUploadSessions(t.Context(), func(_ context.Context, box, path string, overwrite bool) (fileUploadTarget, error) {
		if box != "box" || path != "/target" || overwrite {
			t.Fatalf("unexpected preparation: box=%q path=%q overwrite=%t", box, path, overwrite)
		}
		return fileUploadTarget{copy: func(_ context.Context, body io.Reader) error {
			data, err := io.ReadAll(body)
			copied <- string(data)
			return err
		}}, nil
	})
	handler := gin.New()
	root := "/v1/boxes/box/file-uploads"
	sessions.Register(handler.Group("/v1/boxes"))
	request := func(method, path, body, actor, offset string) *httptest.ResponseRecorder {
		req := httptest.NewRequest(method, path, strings.NewReader(body))
		req.Header.Set(uploadOrganizationHeader, "org")
		req.Header.Set(uploadPrincipalHeader, actor)
		req.Header.Set("Content-Type", "application/json")
		if offset != "" {
			req.Header.Set(uploadOffsetHeader, offset)
			req.Header.Set("Content-Type", "Application/Octet-Stream\t; version=1")
		}
		response := httptest.NewRecorder()
		handler.ServeHTTP(response, req)
		return response
	}
	created := request(http.MethodPost, root, "{\"path\":\"/target\",\"overwrite\":false}", "u", "")
	if created.Code != http.StatusCreated {
		t.Fatalf("create: %d %s", created.Code, created.Body)
	}
	var createdBody map[string]any
	if err := json.Unmarshal(created.Body.Bytes(), &createdBody); err != nil {
		t.Fatal(err)
	}
	id, ok := createdBody["upload_id"].(string)
	if !ok || id == "" {
		t.Fatalf("missing upload ID: %v", createdBody)
	}
	upload := root + "/" + id
	if got := request(http.MethodPatch, upload, "wrong", "other", "0"); got.Code != http.StatusNotFound {
		t.Fatalf("cross-principal append: %d %s", got.Code, got.Body)
	}
	if got := request(http.MethodPatch, upload, "first", "u", "0"); got.Code != http.StatusNoContent || got.Header().Get(uploadOffsetHeader) != "5" {
		t.Fatalf("first append: %d %v %s", got.Code, got.Header(), got.Body)
	}
	if got := request(http.MethodPatch, upload, "duplicate", "u", "0"); got.Code != http.StatusConflict {
		t.Fatalf("duplicate append: %d %s", got.Code, got.Body)
	}
	short := httptest.NewRequest(http.MethodPatch, upload, strings.NewReader("tiny"))
	short.ContentLength = 10
	short.Header.Set(uploadOffsetHeader, "5")
	short.Header.Set(uploadOrganizationHeader, "org")
	short.Header.Set(uploadPrincipalHeader, "u")
	short.Header.Set("Content-Type", "application/octet-stream")
	shortResponse := httptest.NewRecorder()
	handler.ServeHTTP(shortResponse, short)
	if shortResponse.Code != http.StatusBadRequest {
		t.Fatalf("short append: %d %s", shortResponse.Code, shortResponse.Body)
	}
	if got := request(http.MethodPatch, upload, "last", "u", "5"); got.Code != http.StatusNoContent || got.Header().Get(uploadOffsetHeader) != "9" {
		t.Fatalf("second append: %d %v %s", got.Code, got.Header(), got.Body)
	}
	for range 2 {
		if got := request(http.MethodPost, upload+"/complete", "{\"total_bytes\":9}", "u", ""); got.Code != http.StatusNoContent {
			t.Fatalf("complete: %d %s", got.Code, got.Body)
		}
	}
	if data := <-copied; data != "firstlast" {
		t.Fatalf("copied %q, want firstlast", data)
	}
	select {
	case data := <-copied:
		t.Fatalf("a second extraction ran: %q", data)
	default:
	}
}

func TestFileUploadRejectsOversizedMetadata(t *testing.T) {
	gin.SetMode(gin.TestMode)
	sessions := NewFileUploadSessions(t.Context(), func(context.Context, string, string, bool) (fileUploadTarget, error) {
		return fileUploadTarget{copy: func(context.Context, io.Reader) error { return nil }}, nil
	})
	router := gin.New()
	sessions.Register(router.Group("/v1/boxes"))
	request := newUploadTestRequest(http.MethodPost, "", `{"path":"/target"}`+strings.Repeat(" ", 8192))
	request.URL.Path = "/v1/boxes/box/file-uploads"
	response := uploadTestResponse(router, request)
	if response.Code != http.StatusBadRequest {
		t.Fatalf("oversized metadata should be rejected: got %d %s", response.Code, response.Body)
	}
}

func TestFileUploadMetadataOverwrite(t *testing.T) {
	gin.SetMode(gin.TestMode)
	for _, tt := range []struct {
		name      string
		field     string
		overwrite bool
		status    int
	}{
		{"omitted", "", true, http.StatusCreated},
		{"true", `,"overwrite":true`, true, http.StatusCreated},
		{"false", `,"overwrite":false`, false, http.StatusCreated},
		{"null", `,"overwrite":null`, false, http.StatusBadRequest},
		{"string", `,"overwrite":"true"`, false, http.StatusBadRequest},
		{"number", `,"overwrite":1`, false, http.StatusBadRequest},
	} {
		t.Run(tt.name, func(t *testing.T) {
			prepared := false
			sessions := NewFileUploadSessions(t.Context(), func(_ context.Context, _, _ string, overwrite bool) (fileUploadTarget, error) {
				prepared = true
				if overwrite != tt.overwrite {
					t.Fatalf("overwrite = %t, want %t", overwrite, tt.overwrite)
				}
				return fileUploadTarget{copy: func(context.Context, io.Reader) error { return nil }}, nil
			})
			router := gin.New()
			sessions.Register(router.Group("/v1/boxes"))
			request := newUploadTestRequest(http.MethodPost, "", `{"path":"/target"`+tt.field+`}`)
			request.URL.Path = "/v1/boxes/box/file-uploads"
			response := uploadTestResponse(router, request)
			if response.Code != tt.status || prepared != (tt.status == http.StatusCreated) {
				t.Fatalf("unexpected create: status=%d prepared=%t body=%s", response.Code, prepared, response.Body)
			}
		})
	}
}

func TestFileUploadIneligibleGuestCreatesNoSession(t *testing.T) {
	gin.SetMode(gin.TestMode)
	sessions := NewFileUploadSessions(t.Context(), func(context.Context, string, string, bool) (fileUploadTarget, error) {
		return fileUploadTarget{}, &boxlite.Error{Code: boxlite.ErrUnsupported, Message: "guest requires an upgrade"}
	})
	router := gin.New()
	sessions.Register(router.Group("/v1/boxes"))
	request := newUploadTestRequest(http.MethodPost, "", `{"path":"/target"}`)
	request.URL.Path = "/v1/boxes/box/file-uploads"
	response := uploadTestResponse(router, request)
	if response.Code != http.StatusNotImplemented || !strings.Contains(response.Body.String(), `"code":"file_upload_chunks_unavailable"`) {
		t.Fatalf("ineligible Guest: %d %s", response.Code, response.Body)
	}
	sessions.mu.Lock()
	defer sessions.mu.Unlock()
	if len(sessions.uploads) != 0 {
		t.Fatal("an ineligible Guest acquired an upload session")
	}
}

func TestFileUploadStoppedBoxDoesNotAcceptFirstChunk(t *testing.T) {
	for _, source := range []string{"managed stop", "replaced VM"} {
		t.Run(source, func(t *testing.T) {
			lifetime, stop := context.WithCancel(t.Context())
			defer stop()
			router, session := uploadRouteFixture(t, nil)
			var checkLive func(context.Context) error
			if source == "replaced VM" {
				checkLive = func(context.Context) error { return errUploadBoxStopped }
			}
			session.bindTarget(fileUploadTarget{lifetime: lifetime, checkLive: checkLive})
			if source == "managed stop" {
				stop()
			}
			request := newUploadTestRequest(http.MethodPatch, "", "chunk")
			request.Body = unreadUploadChunk{t: t}
			response := uploadTestResponse(router, request)
			if response.Code != http.StatusConflict || response.Header().Get(uploadOffsetHeader) != "" {
				t.Fatalf("stale session accepted a chunk: %d %s", response.Code, response.Body)
			}
			requireUploadStatus(t, router, "cancelled", "box_stopped")
		})
	}
}

func TestFileUploadSessionIdleExpiryCancelsIdempotently(t *testing.T) {
	router, idle := uploadRouteFixture(t, nil)
	idle.mu.Lock()
	idle.nextExpiry = time.Now().Add(-time.Second)
	idle.mu.Unlock()
	requireUploadStatus(t, router, "cancelled", "upload_timeout")
	for range 2 {
		if res := uploadTestResponse(router, newUploadTestRequest(http.MethodDelete, "", "")); res.Code != http.StatusNoContent {
			t.Fatalf("cancel: %d %s", res.Code, res.Body)
		}
	}
}

func TestFileUploadSessionReplaysBoundedTypedError(t *testing.T) {
	router, _ := uploadRouteFixture(t, func(_ context.Context, body io.Reader) error {
		if _, err := io.Copy(io.Discard, body); err != nil {
			return err
		}
		return &boxlite.Error{Code: boxlite.ErrAlreadyExists, Message: strings.Repeat("é", 5000)}
	})
	if res := uploadTestResponse(router, newUploadTestRequest(http.MethodPatch, "", "data")); res.Code != http.StatusNoContent {
		t.Fatalf("append: %d %s", res.Code, res.Body)
	}
	var detail string
	for _, call := range []struct{ method, suffix, body string }{
		{http.MethodPost, "/complete", "{\"total_bytes\":4}"},
		{http.MethodGet, "", ""},
		{http.MethodPost, "/complete", "{\"total_bytes\":4}"},
	} {
		res := uploadTestResponse(router, newUploadTestRequest(call.method, call.suffix, call.body))
		wantStatus := http.StatusConflict
		if call.method == http.MethodGet {
			wantStatus = http.StatusOK
		}
		if res.Code != wantStatus {
			t.Fatalf("%s: status %d, want %d", call.method, res.Code, wantStatus)
		}
		var body map[string]any
		if err := json.Unmarshal(res.Body.Bytes(), &body); err != nil {
			t.Fatal(err)
		}
		message, errorType, code, ok := errorEnvelope(body)
		if !ok || errorType != "AlreadyExistsError" || code != "already_exists" ||
			len(message) == 0 || len(message) > 2048 || !utf8.ValidString(message) ||
			(detail != "" && message != detail) {
			t.Fatalf("%s returned a changed or unbounded typed error", call.method)
		}
		detail = message
	}
}

func TestFileUploadCancelInterruptsStalledRequestBody(t *testing.T) {
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	router, session := uploadRouteFixture(t, nil, PreserveFileUploadReadWriter, sloggin.New(logger))
	server := httptest.NewServer(router)
	defer server.Close()
	conn, err := net.Dial("tcp", server.Listener.Addr().String())
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	if _, err := io.WriteString(conn, "PATCH "+testUploadPath+" HTTP/1.1\r\nHost: localhost\r\n"+
		"Content-Type: application/octet-stream\r\nContent-Length: 5\r\n"+
		uploadOffsetHeader+": 0\r\n"+uploadOrganizationHeader+": org\r\n"+uploadPrincipalHeader+": user\r\n\r\nx"); err != nil {
		t.Fatal(err)
	}
	deadline := time.Now().Add(5 * time.Second)
	for {
		session.mu.Lock()
		admitted := session.appending
		session.mu.Unlock()
		if admitted {
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("stalled append never reserved a slot")
		}
		time.Sleep(5 * time.Millisecond)
	}
	if res := uploadTestResponse(router, newUploadTestRequest(http.MethodDelete, "", "")); res.Code != http.StatusNoContent {
		t.Fatalf("cancel: %d %s", res.Code, res.Body)
	}
	if err := conn.SetReadDeadline(time.Now().Add(time.Second)); err != nil {
		t.Fatal(err)
	}
	response, err := http.ReadResponse(bufio.NewReader(conn), nil)
	if err != nil {
		t.Fatalf("cancel did not interrupt the body read: %v", err)
	}
	defer response.Body.Close()
	var errBody map[string]any
	if err := json.NewDecoder(response.Body).Decode(&errBody); err != nil {
		t.Fatalf("decode cancel response: %v", err)
	}
	_, _, code, ok := errorEnvelope(errBody)
	if response.StatusCode != http.StatusConflict || !response.Close || !ok || code != "upload_state_conflict" {
		t.Fatalf("cancelled HTTP/1 PATCH should return 409 upload_state_conflict and close: status=%d close=%t code=%q", response.StatusCode, response.Close, code)
	}
	requireUploadStatus(t, router, "cancelled", "upload_state_conflict")
	session.mu.Lock()
	defer session.mu.Unlock()
	if session.appending {
		t.Fatal("cancelled append still holds admission")
	}
}

func TestFileUploadCreateQuotaFullSkipsPrepare(t *testing.T) {
	gin.SetMode(gin.TestMode)

	t.Run("per_org", func(t *testing.T) {
		var prepareCalls atomic.Int32
		sessions := NewFileUploadSessions(t.Context(), func(context.Context, string, string, bool) (fileUploadTarget, error) {
			prepareCalls.Add(1)
			return fileUploadTarget{copy: func(context.Context, io.Reader) error { return nil }}, nil
		})
		router := gin.New()
		sessions.Register(router.Group("/v1/boxes"))

		for i := range 4 {
			res := uploadTestResponse(router, newUploadCreateRequest("org-a", "user", fmt.Sprintf("box-%d", i), `{"path":"/target"}`))
			if res.Code != http.StatusCreated {
				t.Fatalf("seed create %d: status=%d body=%s", i, res.Code, res.Body)
			}
		}

		prepareCalls.Store(0)
		res := uploadTestResponse(router, newUploadCreateRequest("org-a", "user", "box-4", `{"path":"/target"}`))
		if res.Code != http.StatusTooManyRequests {
			t.Fatalf("5th org create status = %d, want 429: %s", res.Code, res.Body)
		}
		if got := res.Header().Get("Retry-After"); got != "5" {
			t.Fatalf("Retry-After = %q, want 5", got)
		}
		var body map[string]any
		if err := json.Unmarshal(res.Body.Bytes(), &body); err != nil {
			t.Fatal(err)
		}
		if _, _, code, ok := errorEnvelope(body); !ok || code != "upload_capacity" {
			t.Fatalf("unexpected error body: %s", res.Body)
		}
		if calls := prepareCalls.Load(); calls != 0 {
			t.Fatalf("prepare() called %d times when org quota full, want 0", calls)
		}
	})

	t.Run("global", func(t *testing.T) {
		var prepareCalls atomic.Int32
		sessions := NewFileUploadSessions(t.Context(), func(context.Context, string, string, bool) (fileUploadTarget, error) {
			prepareCalls.Add(1)
			return fileUploadTarget{copy: func(context.Context, io.Reader) error { return nil }}, nil
		})
		router := gin.New()
		sessions.Register(router.Group("/v1/boxes"))

		for orgIdx := range 4 {
			org := fmt.Sprintf("org-%d", orgIdx)
			for i := range 4 {
				res := uploadTestResponse(router, newUploadCreateRequest(org, "user", fmt.Sprintf("box-%d", i), `{"path":"/target"}`))
				if res.Code != http.StatusCreated {
					t.Fatalf("seed create %s/%d: status=%d body=%s", org, i, res.Code, res.Body)
				}
			}
		}

		prepareCalls.Store(0)
		res := uploadTestResponse(router, newUploadCreateRequest("org-4", "user", "box-0", `{"path":"/target"}`))
		if res.Code != http.StatusTooManyRequests {
			t.Fatalf("17th global create status = %d, want 429: %s", res.Code, res.Body)
		}
		if got := res.Header().Get("Retry-After"); got != "5" {
			t.Fatalf("Retry-After = %q, want 5", got)
		}
		var body map[string]any
		if err := json.Unmarshal(res.Body.Bytes(), &body); err != nil {
			t.Fatal(err)
		}
		if _, _, code, ok := errorEnvelope(body); !ok || code != "upload_capacity" {
			t.Fatalf("unexpected error body: %s", res.Body)
		}
		if calls := prepareCalls.Load(); calls != 0 {
			t.Fatalf("prepare() called %d times when global quota full, want 0", calls)
		}
	})
}

func TestFileUploadCreateConcurrentRespectsQuota(t *testing.T) {
	gin.SetMode(gin.TestMode)

	type createResult struct {
		status     int
		retryAfter string
	}

	runConcurrent := func(t *testing.T, orgs []string, perOrg, wantAdmitted int) {
		t.Helper()
		total := len(orgs) * perOrg
		entered := make(chan struct{}, total)
		release := make(chan struct{})
		var prepareCalls atomic.Int32

		sessions := NewFileUploadSessions(t.Context(), func(ctx context.Context, _, _ string, _ bool) (fileUploadTarget, error) {
			prepareCalls.Add(1)
			entered <- struct{}{}
			select {
			case <-release:
				return fileUploadTarget{copy: func(context.Context, io.Reader) error { return nil }}, nil
			case <-ctx.Done():
				return fileUploadTarget{}, ctx.Err()
			}
		})
		router := gin.New()
		sessions.Register(router.Group("/v1/boxes"))

		results := make(chan createResult, total)
		var wg sync.WaitGroup
		for _, org := range orgs {
			for i := range perOrg {
				wg.Add(1)
				go func(org string, idx int) {
					defer wg.Done()
					res := uploadTestResponse(router, newUploadCreateRequest(org, "user", fmt.Sprintf("box-%s-%d", org, idx), `{"path":"/target"}`))
					results <- createResult{status: res.Code, retryAfter: res.Header().Get("Retry-After")}
				}(org, i)
			}
		}

		for i := range wantAdmitted {
			select {
			case <-entered:
			case <-time.After(5 * time.Second):
				close(release)
				wg.Wait()
				t.Fatalf("timed out waiting for admitted request %d/%d in prepare()", i+1, wantAdmitted)
			}
		}

		wantRejected := total - wantAdmitted
		for i := range wantRejected {
			select {
			case r := <-results:
				if r.status != http.StatusTooManyRequests || r.retryAfter != "5" {
					close(release)
					wg.Wait()
					t.Fatalf("rejected request %d: status=%d Retry-After=%q, want 429/5", i, r.status, r.retryAfter)
				}
			case <-time.After(5 * time.Second):
				close(release)
				wg.Wait()
				t.Fatalf("timed out waiting for rejected request %d/%d", i+1, wantRejected)
			}
		}

		if calls := int(prepareCalls.Load()); calls != wantAdmitted {
			close(release)
			wg.Wait()
			t.Fatalf("prepareCalls while blocked = %d, want %d", calls, wantAdmitted)
		}

		close(release)
		for i := range wantAdmitted {
			select {
			case r := <-results:
				if r.status != http.StatusCreated {
					wg.Wait()
					t.Fatalf("admitted request %d: status=%d, want 201", i, r.status)
				}
			case <-time.After(5 * time.Second):
				wg.Wait()
				t.Fatalf("timed out waiting for admitted request %d/%d to finish", i+1, wantAdmitted)
			}
		}
		wg.Wait()

		if calls := int(prepareCalls.Load()); calls != wantAdmitted {
			t.Fatalf("final prepareCalls = %d, want %d", calls, wantAdmitted)
		}
	}

	t.Run("per_org", func(t *testing.T) {
		runConcurrent(t, []string{"org-concurrent"}, 12, 4)
	})

	t.Run("global", func(t *testing.T) {
		runConcurrent(t, []string{"org-0", "org-1", "org-2", "org-3", "org-4", "org-5"}, 4, 16)
	})
}

func TestFileUploadCreateFailureReleasesReservation(t *testing.T) {
	gin.SetMode(gin.TestMode)

	t.Run("prepare_error", func(t *testing.T) {
		var shouldFail atomic.Bool
		shouldFail.Store(true)
		sessions := NewFileUploadSessions(t.Context(), func(context.Context, string, string, bool) (fileUploadTarget, error) {
			if shouldFail.Load() {
				return fileUploadTarget{}, errors.New("prepare failed")
			}
			return fileUploadTarget{copy: func(context.Context, io.Reader) error { return nil }}, nil
		})
		router := gin.New()
		sessions.Register(router.Group("/v1/boxes"))

		for i := range 4 {
			res := uploadTestResponse(router, newUploadCreateRequest("org-err", "user", fmt.Sprintf("box-%d", i), `{"path":"/target"}`))
			if res.Code != http.StatusInternalServerError {
				t.Fatalf("failed create %d: status=%d, want 500: %s", i, res.Code, res.Body)
			}
		}

		sessions.mu.Lock()
		pendingAll, pendingOrgLen := sessions.pendingAll, len(sessions.pendingOrg)
		sessions.mu.Unlock()
		if pendingAll != 0 || pendingOrgLen != 0 {
			t.Fatalf("leaked reservation after prepare error: pendingAll=%d len(pendingOrg)=%d", pendingAll, pendingOrgLen)
		}

		shouldFail.Store(false)
		res := uploadTestResponse(router, newUploadCreateRequest("org-err", "user", "box-ok", `{"path":"/target"}`))
		if res.Code != http.StatusCreated {
			t.Fatalf("subsequent create after prepare errors: status=%d, want 201: %s", res.Code, res.Body)
		}
	})

	t.Run("request_canceled_during_prepare", func(t *testing.T) {
		ctx, cancel := context.WithCancel(t.Context())
		defer cancel()
		sessions := NewFileUploadSessions(t.Context(), func(context.Context, string, string, bool) (fileUploadTarget, error) {
			cancel() // PrepareBoxliteFileUpload can succeed after the caller disconnects.
			return fileUploadTarget{lifetime: t.Context()}, nil
		})
		router := gin.New()
		sessions.Register(router.Group("/v1/boxes"))

		req := newUploadCreateRequest("org", "user", "box", `{"path":"/target"}`)
		res := uploadTestResponse(router, req.WithContext(ctx))
		sessions.mu.Lock()
		uploads, pending, orgs := len(sessions.uploads), sessions.pendingAll, len(sessions.pendingOrg)
		sessions.mu.Unlock()
		if ctx.Err() == nil || res.Code == http.StatusCreated || uploads != 0 || pending != 0 || orgs != 0 {
			t.Errorf("canceled create: err=%v status=%d uploads=%d pendingAll=%d len(pendingOrg)=%d", ctx.Err(), res.Code, uploads, pending, orgs)
		}
		for i := range 4 {
			res := uploadTestResponse(router, newUploadCreateRequest("org", "user", "box", `{"path":"/target"}`))
			if res.Code != http.StatusCreated {
				t.Fatalf("create %d after cancellation: status=%d body=%s", i, res.Code, res.Body)
			}
		}
	})

	t.Run("canceled_lifetime", func(t *testing.T) {
		canceledCtx, cancel := context.WithCancel(t.Context())
		cancel()

		var returnCanceled atomic.Bool
		returnCanceled.Store(true)
		sessions := NewFileUploadSessions(t.Context(), func(context.Context, string, string, bool) (fileUploadTarget, error) {
			if returnCanceled.Load() {
				return fileUploadTarget{
					lifetime: canceledCtx,
					copy:     func(context.Context, io.Reader) error { return nil },
				}, nil
			}
			return fileUploadTarget{
				lifetime: t.Context(),
				copy:     func(context.Context, io.Reader) error { return nil },
			}, nil
		})
		router := gin.New()
		sessions.Register(router.Group("/v1/boxes"))

		res := uploadTestResponse(router, newUploadCreateRequest("org-stop", "user", "box-0", `{"path":"/target"}`))
		if res.Code != http.StatusConflict {
			t.Fatalf("canceled lifetime create: status=%d, want 409: %s", res.Code, res.Body)
		}
		var body map[string]any
		if err := json.Unmarshal(res.Body.Bytes(), &body); err != nil {
			t.Fatal(err)
		}
		if _, _, code, ok := errorEnvelope(body); !ok || code != "box_stopped" {
			t.Fatalf("unexpected error body: %s", res.Body)
		}

		sessions.mu.Lock()
		uploadsLen, pendingAll, pendingOrgLen := len(sessions.uploads), sessions.pendingAll, len(sessions.pendingOrg)
		sessions.mu.Unlock()
		if uploadsLen != 0 || pendingAll != 0 || pendingOrgLen != 0 {
			t.Fatalf("leaked state after canceled lifetime: uploads=%d pendingAll=%d len(pendingOrg)=%d", uploadsLen, pendingAll, pendingOrgLen)
		}

		returnCanceled.Store(false)
		res = uploadTestResponse(router, newUploadCreateRequest("org-stop", "user", "box-1", `{"path":"/target"}`))
		if res.Code != http.StatusCreated {
			t.Fatalf("subsequent create after canceled lifetime: status=%d, want 201: %s", res.Code, res.Body)
		}
	})
}

func requireHTTP1RejectedAndClosed(t *testing.T, addr, raw string, wantStatus int) {
	t.Helper()
	conn, err := net.Dial("tcp", addr)
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	if _, err := io.WriteString(conn, raw); err != nil {
		t.Fatal(err)
	}
	if err := conn.SetReadDeadline(time.Now().Add(time.Second)); err != nil {
		t.Fatal(err)
	}
	reader := bufio.NewReader(conn)
	resp, err := http.ReadResponse(reader, nil)
	if err != nil {
		t.Fatalf("read HTTP/1 response: %v", err)
	}
	_, _ = io.Copy(io.Discard, resp.Body)
	resp.Body.Close()
	if resp.StatusCode != wantStatus {
		t.Fatalf("status=%d, want %d", resp.StatusCode, wantStatus)
	}
	if !resp.Close {
		t.Fatalf("expected Connection: close on early-rejected HTTP/1 request with unread body")
	}
	// Keep the client write half open and verify the server itself closes TCP
	// after finishRequest instead of blocking in reqBody.Close.
	if err := conn.SetReadDeadline(time.Now().Add(time.Second)); err != nil {
		t.Fatal(err)
	}
	if _, err := reader.ReadByte(); !errors.Is(err, io.EOF) {
		t.Fatalf("expected server to close TCP connection with EOF, got %v", err)
	}
}

func TestFileUploadHTTP1EarlyRejectDoesNotBlockOnUnreadBody(t *testing.T) {
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	router, _ := uploadRouteFixture(t, func(context.Context, io.Reader) error { return nil },
		PreserveFileUploadReadWriter, sloggin.New(logger))
	server := httptest.NewServer(router)
	defer server.Close()
	addr := server.Listener.Addr().String()

	t.Run("append_early_rejections", func(t *testing.T) {
		cases := []struct {
			name       string
			raw        string
			wantStatus int
		}{
			{
				name: "invalid_offset",
				raw: "PATCH " + testUploadPath + " HTTP/1.1\r\nHost: localhost\r\n" +
					"Content-Type: application/octet-stream\r\nContent-Length: 5\r\n" +
					uploadOffsetHeader + ": bad\r\n" + uploadOrganizationHeader + ": org\r\n" +
					uploadPrincipalHeader + ": user\r\n\r\nx",
				wantStatus: http.StatusBadRequest,
			},
			{
				name: "oversized_chunk",
				raw: fmt.Sprintf("PATCH "+testUploadPath+" HTTP/1.1\r\nHost: localhost\r\n"+
					"Content-Type: application/octet-stream\r\nContent-Length: %d\r\n"+
					uploadOffsetHeader+": 0\r\n"+uploadOrganizationHeader+": org\r\n"+
					uploadPrincipalHeader+": user\r\n\r\nx", fileUploadChunkBytes+1),
				wantStatus: http.StatusRequestEntityTooLarge,
			},
			{
				name: "chunked_transfer_encoding",
				raw: "PATCH " + testUploadPath + " HTTP/1.1\r\nHost: localhost\r\n" +
					"Content-Type: application/octet-stream\r\nTransfer-Encoding: chunked\r\n" +
					uploadOffsetHeader + ": 0\r\n" + uploadOrganizationHeader + ": org\r\n" +
					uploadPrincipalHeader + ": user\r\n\r\n1\r\nx\r\n",
				wantStatus: http.StatusBadRequest,
			},
			{
				name: "lookup_not_found",
				raw: "PATCH /v1/boxes/box/file-uploads/missing HTTP/1.1\r\nHost: localhost\r\n" +
					"Content-Type: application/octet-stream\r\nContent-Length: 5\r\n" +
					uploadOffsetHeader + ": 0\r\n" + uploadOrganizationHeader + ": org\r\n" +
					uploadPrincipalHeader + ": user\r\n\r\nx",
				wantStatus: http.StatusNotFound,
			},
			{
				name: "begin_append_offset_conflict",
				raw: "PATCH " + testUploadPath + " HTTP/1.1\r\nHost: localhost\r\n" +
					"Content-Type: application/octet-stream\r\nContent-Length: 5\r\n" +
					uploadOffsetHeader + ": 5\r\n" + uploadOrganizationHeader + ": org\r\n" +
					uploadPrincipalHeader + ": user\r\n\r\nx",
				wantStatus: http.StatusConflict,
			},
		}
		for _, tc := range cases {
			t.Run(tc.name, func(t *testing.T) {
				requireHTTP1RejectedAndClosed(t, addr, tc.raw, tc.wantStatus)
			})
		}
	})

	t.Run("create_and_complete_unread_body", func(t *testing.T) {
		createSessions := NewFileUploadSessions(t.Context(), func(context.Context, string, string, bool) (fileUploadTarget, error) {
			return fileUploadTarget{lifetime: t.Context(), copy: func(context.Context, io.Reader) error { return nil }}, nil
		})
		createRouter := gin.New()
		createRouter.Use(PreserveFileUploadReadWriter, sloggin.New(logger))
		createSessions.Register(createRouter.Group("/v1/boxes"))
		createServer := httptest.NewServer(createRouter)
		defer createServer.Close()
		createAddr := createServer.Listener.Addr().String()

		for _, tc := range []struct {
			name       string
			target     string
			raw        string
			wantStatus int
		}{
			{
				name:   "create_missing_owner",
				target: createAddr,
				raw: "POST /v1/boxes/box/file-uploads HTTP/1.1\r\nHost: localhost\r\n" +
					"Content-Type: application/json\r\nContent-Length: 20\r\n\r\n{\"path\":\"/a\"",
				wantStatus: http.StatusBadRequest,
			},
			{
				name:   "create_trailing_json",
				target: createAddr,
				raw: "POST /v1/boxes/box/file-uploads HTTP/1.1\r\nHost: localhost\r\n" +
					"Content-Type: application/json\r\nContent-Length: 30\r\n" +
					uploadOrganizationHeader + ": org\r\n" + uploadPrincipalHeader + ": user\r\n\r\n" +
					"{\"path\":\"/a\"} {\"x\":1}",
				wantStatus: http.StatusBadRequest,
			},
			{
				name:   "complete_not_found",
				target: addr,
				raw: "POST /v1/boxes/box/file-uploads/missing/complete HTTP/1.1\r\nHost: localhost\r\n" +
					"Content-Type: application/json\r\nContent-Length: 20\r\n" +
					uploadOrganizationHeader + ": org\r\n" + uploadPrincipalHeader + ": user\r\n\r\n" +
					"{\"total_bytes\":",
				wantStatus: http.StatusNotFound,
			},
			{
				name:   "complete_invalid_json",
				target: addr,
				raw: "POST " + testUploadPath + "/complete HTTP/1.1\r\nHost: localhost\r\n" +
					"Content-Type: application/json\r\nContent-Length: 20\r\n" +
					uploadOrganizationHeader + ": org\r\n" + uploadPrincipalHeader + ": user\r\n\r\n" +
					"{\"total_bytes\":}",
				wantStatus: http.StatusBadRequest,
			},
		} {
			t.Run(tc.name, func(t *testing.T) {
				requireHTTP1RejectedAndClosed(t, tc.target, tc.raw, tc.wantStatus)
			})
		}

		// Normal HTTP/1 keep-alive connection reuse must not be broken.
		conn, err := net.Dial("tcp", createAddr)
		if err != nil {
			t.Fatal(err)
		}
		defer conn.Close()
		reader := bufio.NewReader(conn)
		body1 := `{"path":"/ok1"}`
		body2 := `{"path":"/ok2"}`
		for i, body := range []string{body1, body2} {
			req := fmt.Sprintf("POST /v1/boxes/box/file-uploads HTTP/1.1\r\nHost: localhost\r\n"+
				"Content-Type: application/json\r\nContent-Length: %d\r\n"+
				uploadOrganizationHeader+": org\r\n"+uploadPrincipalHeader+": user\r\n\r\n%s", len(body), body)
			if _, err := io.WriteString(conn, req); err != nil {
				t.Fatalf("write request %d: %v", i, err)
			}
			if err := conn.SetReadDeadline(time.Now().Add(time.Second)); err != nil {
				t.Fatal(err)
			}
			resp, err := http.ReadResponse(reader, nil)
			if err != nil {
				t.Fatalf("read response %d: %v", i, err)
			}
			_, _ = io.Copy(io.Discard, resp.Body)
			resp.Body.Close()
			if resp.StatusCode != http.StatusCreated {
				t.Fatalf("request %d status=%d, want 201", i, resp.StatusCode)
			}
			if resp.Close {
				t.Fatalf("request %d unexpectedly set Connection: close on valid keep-alive request", i)
			}
		}
	})
}

type deadlineObservingListener struct {
	net.Listener
	observing   *atomic.Bool
	expiredSeen *atomic.Bool
}

func (l *deadlineObservingListener) Accept() (net.Conn, error) {
	conn, err := l.Listener.Accept()
	if err != nil {
		return nil, err
	}
	return &deadlineObservingConn{Conn: conn, observing: l.observing, expiredSeen: l.expiredSeen}, nil
}

type deadlineObservingConn struct {
	net.Conn
	observing   *atomic.Bool
	expiredSeen *atomic.Bool
}

func (c *deadlineObservingConn) SetReadDeadline(deadline time.Time) error {
	if c.observing.Load() && !deadline.IsZero() && !deadline.After(time.Now()) {
		c.expiredSeen.Store(true)
	}
	return c.Conn.SetReadDeadline(deadline)
}

func TestFileUploadHTTP1SessionLifecycleAndKeepAlive(t *testing.T) {
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))

	t.Run("status_and_cancel_close_unread_http1_body", func(t *testing.T) {
		router, session := uploadRouteFixture(t, func(context.Context, io.Reader) error { return nil },
			PreserveFileUploadReadWriter, sloggin.New(logger))
		server := httptest.NewServer(router)
		defer server.Close()
		addr := server.Listener.Addr().String()

		requireHTTP1RejectedAndClosed(t, addr,
			"GET "+testUploadPath+" HTTP/1.1\r\nHost: localhost\r\n"+
				"Content-Length: 5\r\n"+
				uploadOrganizationHeader+": org\r\n"+uploadPrincipalHeader+": user\r\n\r\nx",
			http.StatusOK)

		requireHTTP1RejectedAndClosed(t, addr,
			"DELETE "+testUploadPath+" HTTP/1.1\r\nHost: localhost\r\n"+
				"Content-Length: 5\r\n"+
				uploadOrganizationHeader+": org\r\n"+uploadPrincipalHeader+": user\r\n\r\nx",
			http.StatusNoContent)

		// Put the session into a non-cancellable terminal state so DELETE returns 409 Conflict.
		session.mu.Lock()
		session.state = uploadCompleted
		session.mu.Unlock()

		requireHTTP1RejectedAndClosed(t, addr,
			"DELETE "+testUploadPath+" HTTP/1.1\r\nHost: localhost\r\n"+
				"Content-Length: 5\r\n"+
				uploadOrganizationHeader+": org\r\n"+uploadPrincipalHeader+": user\r\n\r\nx",
			http.StatusConflict)
	})

	t.Run("append_checkbox_cancel_preserves_http1_keepalive", func(t *testing.T) {
		router, session := uploadRouteFixture(t, func(context.Context, io.Reader) error { return nil },
			PreserveFileUploadReadWriter, sloggin.New(logger))
		var checks atomic.Int32
		var observing atomic.Bool
		var expiredSeen atomic.Bool
		session.bindTarget(fileUploadTarget{
			lifetime: t.Context(),
			copy:     func(context.Context, io.Reader) error { return nil },
			checkLive: func(ctx context.Context) error {
				if ctx.Err() != nil {
					t.Errorf("requestCtx unexpectedly canceled before checkLive: %v", ctx.Err())
				}
				if checks.Add(1) == 2 {
					observing.Store(true)
					_ = session.abort()
					time.Sleep(20 * time.Millisecond)
					observing.Store(false)
					if ctx.Err() != nil {
						t.Errorf("requestCtx unexpectedly canceled during checkLive: %v", ctx.Err())
					}
				}
				return nil
			},
		})
		server := httptest.NewUnstartedServer(router)
		server.Listener = &deadlineObservingListener{
			Listener:    server.Listener,
			observing:   &observing,
			expiredSeen: &expiredSeen,
		}
		server.Start()
		defer server.Close()

		conn, err := net.Dial("tcp", server.Listener.Addr().String())
		if err != nil {
			t.Fatal(err)
		}
		defer conn.Close()
		reader := bufio.NewReader(conn)

		patchReq := "PATCH " + testUploadPath + " HTTP/1.1\r\nHost: localhost\r\n" +
			"Content-Type: application/octet-stream\r\nContent-Length: 5\r\n" +
			uploadOffsetHeader + ": 0\r\n" + uploadOrganizationHeader + ": org\r\n" +
			uploadPrincipalHeader + ": user\r\n\r\nhello"
		if _, err := io.WriteString(conn, patchReq); err != nil {
			t.Fatal(err)
		}
		if err := conn.SetReadDeadline(time.Now().Add(time.Second)); err != nil {
			t.Fatal(err)
		}
		resp1, err := http.ReadResponse(reader, nil)
		if err != nil {
			t.Fatalf("read PATCH response: %v", err)
		}
		_, _ = io.Copy(io.Discard, resp1.Body)
		resp1.Body.Close()
		if resp1.StatusCode != http.StatusConflict {
			t.Fatalf("PATCH status=%d, want 409", resp1.StatusCode)
		}
		if resp1.Close {
			t.Fatalf("PATCH unexpectedly closed keep-alive connection after full body read")
		}
		if expiredSeen.Load() {
			t.Fatalf("server set an expired read deadline on keep-alive TCP connection after full body read")
		}

		// Reuse the same keep-alive TCP connection for a follow-up GET status request.
		getReq := "GET " + testUploadPath + " HTTP/1.1\r\nHost: localhost\r\n" +
			uploadOrganizationHeader + ": org\r\n" + uploadPrincipalHeader + ": user\r\n\r\n"
		if _, err := io.WriteString(conn, getReq); err != nil {
			t.Fatalf("write follow-up GET: %v", err)
		}
		if err := conn.SetReadDeadline(time.Now().Add(time.Second)); err != nil {
			t.Fatal(err)
		}
		resp2, err := http.ReadResponse(reader, nil)
		if err != nil {
			t.Fatalf("read follow-up GET on keep-alive connection: %v", err)
		}
		_, _ = io.Copy(io.Discard, resp2.Body)
		resp2.Body.Close()
		if resp2.StatusCode != http.StatusOK {
			t.Fatalf("follow-up GET status=%d, want 200", resp2.StatusCode)
		}
	})

	t.Run("append_incomplete_body_closes_http1_connection", func(t *testing.T) {
		router, _ := uploadRouteFixture(t, func(context.Context, io.Reader) error { return nil },
			PreserveFileUploadReadWriter, sloggin.New(logger))
		server := httptest.NewServer(router)
		defer server.Close()

		conn, err := net.Dial("tcp", server.Listener.Addr().String())
		if err != nil {
			t.Fatal(err)
		}
		defer conn.Close()
		if _, err := io.WriteString(conn, "PATCH "+testUploadPath+" HTTP/1.1\r\nHost: localhost\r\n"+
			"Content-Type: application/octet-stream\r\nContent-Length: 5\r\n"+
			uploadOffsetHeader+": 0\r\n"+uploadOrganizationHeader+": org\r\n"+
			uploadPrincipalHeader+": user\r\n\r\nx"); err != nil {
			t.Fatal(err)
		}
		if tcpConn, ok := conn.(*net.TCPConn); ok {
			_ = tcpConn.CloseWrite()
		}
		if err := conn.SetReadDeadline(time.Now().Add(time.Second)); err != nil {
			t.Fatal(err)
		}
		reader := bufio.NewReader(conn)
		resp, err := http.ReadResponse(reader, nil)
		if err != nil {
			t.Fatalf("read 400 response: %v", err)
		}
		_, _ = io.Copy(io.Discard, resp.Body)
		resp.Body.Close()
		if resp.StatusCode != http.StatusBadRequest || !resp.Close {
			t.Fatalf("incomplete PATCH should return 400 with Connection: close, got status=%d close=%t", resp.StatusCode, resp.Close)
		}
		if err := conn.SetReadDeadline(time.Now().Add(time.Second)); err != nil {
			t.Fatal(err)
		}
		if _, err := reader.ReadByte(); !errors.Is(err, io.EOF) {
			t.Fatalf("expected server to close TCP connection with EOF, got %v", err)
		}
	})
}

func TestFileUploadCancelBypassesCheckBoxAndEnforcesOwnershipAndState(t *testing.T) {
	t.Run("receiving_session_cancels_when_checkLive_fails", func(t *testing.T) {
		router, session := uploadRouteFixture(t, nil)
		var checkLiveCalls atomic.Int32
		session.bindTarget(fileUploadTarget{
			lifetime: t.Context(),
			checkLive: func(context.Context) error {
				checkLiveCalls.Add(1)
				return &boxlite.Error{Code: boxlite.ErrRpc, Message: "transient info failure"}
			},
		})

		res := uploadTestResponse(router, newUploadTestRequest(http.MethodDelete, "", ""))
		if res.Code != http.StatusNoContent {
			t.Fatalf("DELETE status = %d, want 204: %s", res.Code, res.Body.String())
		}
		if calls := checkLiveCalls.Load(); calls != 0 {
			t.Fatalf("checkLive called %d times, want 0", calls)
		}
		if session.ctx.Err() == nil {
			t.Fatalf("session.ctx was not canceled after DELETE")
		}
		session.mu.Lock()
		state := session.state
		session.mu.Unlock()
		if state != uploadCancelled {
			t.Fatalf("session.state = %q, want %q", state, uploadCancelled)
		}
	})

	t.Run("owner_mismatch_returns_404", func(t *testing.T) {
		router, _ := uploadRouteFixture(t, nil)
		req := newUploadTestRequest(http.MethodDelete, "", "")
		req.Header.Set(uploadPrincipalHeader, "other-user")

		res := uploadTestResponse(router, req)
		if res.Code != http.StatusNotFound || !strings.Contains(res.Body.String(), "upload_not_found") {
			t.Fatalf("DELETE status = %d, want 404 upload_not_found: %s", res.Code, res.Body.String())
		}
	})

	t.Run("completed_session_returns_409", func(t *testing.T) {
		router, session := uploadRouteFixture(t, nil)
		session.mu.Lock()
		session.state = uploadCompleted
		session.mu.Unlock()

		res := uploadTestResponse(router, newUploadTestRequest(http.MethodDelete, "", ""))
		if res.Code != http.StatusConflict || !strings.Contains(res.Body.String(), "upload_state_conflict") {
			t.Fatalf("DELETE status = %d, want 409 upload_state_conflict: %s", res.Code, res.Body.String())
		}
	})
}

type errUploadBody struct {
	read func([]byte) (int, error)
}

func (b errUploadBody) Read(p []byte) (int, error) { return b.read(p) }
func (errUploadBody) Close() error                 { return nil }

func TestFileUploadAppendReadTimeout(t *testing.T) {
	for name, deadline := range map[string]error{
		"os_deadline_exceeded":  os.ErrDeadlineExceeded,
		"body_context_deadline": context.DeadlineExceeded,
	} {
		t.Run(name, func(t *testing.T) {
			router, session := uploadRouteFixture(t, nil)
			req := newUploadTestRequest(http.MethodPatch, "", "chunk")
			req.Body = errUploadBody{read: func([]byte) (int, error) {
				return 0, fmt.Errorf("read tcp: %w", deadline)
			}}
			res := uploadTestResponse(router, req)
			var body map[string]any
			if err := json.Unmarshal(res.Body.Bytes(), &body); err != nil {
				t.Fatal(err)
			}
			_, errType, code, ok := errorEnvelope(body)
			if res.Code != http.StatusGatewayTimeout || !ok || errType != "TimeoutError" || code != "upload_timeout" {
				t.Fatalf("status=%d type=%q code=%q body=%s, want 504 TimeoutError/upload_timeout", res.Code, errType, code, res.Body)
			}
			session.mu.Lock()
			appending := session.appending
			session.mu.Unlock()
			if appending {
				t.Fatal("timed out append still holds admission")
			}
			requireUploadStatus(t, router, "receiving", "")
		})

	}
	t.Run("request_context_deadline", func(t *testing.T) {
		router, session := uploadRouteFixture(t, nil)
		ctx, cancel := context.WithTimeout(t.Context(), 50*time.Millisecond)
		defer cancel()
		var entered atomic.Bool
		req := newUploadTestRequest(http.MethodPatch, "", "chunk").WithContext(ctx)
		req.Body = errUploadBody{read: func([]byte) (int, error) {
			entered.Store(true)
			<-ctx.Done()
			return 0, ctx.Err()
		}}
		res := uploadTestResponse(router, req)
		if !entered.Load() {
			t.Fatal("body Read was not entered before request context deadline")
		}
		var body map[string]any
		if err := json.Unmarshal(res.Body.Bytes(), &body); err != nil {
			t.Fatal(err)
		}
		_, errType, code, ok := errorEnvelope(body)
		if res.Code != http.StatusGatewayTimeout || !ok || errType != "TimeoutError" || code != "upload_timeout" {
			t.Fatalf("status=%d type=%q code=%q body=%s, want 504 TimeoutError/upload_timeout", res.Code, errType, code, res.Body)
		}
		session.mu.Lock()
		appending := session.appending
		session.mu.Unlock()
		if appending {
			t.Fatal("timed out append still holds admission")
		}
	})

	t.Run("session_idle_expiry_during_read", func(t *testing.T) {
		gin.SetMode(gin.TestMode)
		var clockMu sync.Mutex
		now := time.Now()
		clock := func() time.Time {
			clockMu.Lock()
			defer clockMu.Unlock()
			return now
		}
		sessions := NewFileUploadSessions(t.Context(), nil)
		session := newFileUploadSessionWithClock(t.Context(), uploadOwner{organization: "org", principal: "user", box: "box"}, nil, clock)
		sessions.mu.Lock()
		sessions.uploads["upload"] = session
		sessions.mu.Unlock()
		router := gin.New()
		sessions.Register(router.Group("/v1/boxes"))

		req := newUploadTestRequest(http.MethodPatch, "", "chunk")
		req.Body = errUploadBody{read: func([]byte) (int, error) {
			clockMu.Lock()
			now = now.Add(fileUploadIdle + time.Second)
			clockMu.Unlock()
			return 0, fmt.Errorf("read tcp: %w", os.ErrDeadlineExceeded)
		}}
		res := uploadTestResponse(router, req)
		var body map[string]any
		if err := json.Unmarshal(res.Body.Bytes(), &body); err != nil {
			t.Fatal(err)
		}
		_, errType, code, ok := errorEnvelope(body)
		if res.Code != http.StatusGatewayTimeout || !ok || errType != "TimeoutError" || code != "upload_timeout" {
			t.Fatalf("status=%d type=%q code=%q body=%s, want 504 TimeoutError/upload_timeout", res.Code, errType, code, res.Body)
		}
		session.mu.Lock()
		appending := session.appending
		session.mu.Unlock()
		if appending {
			t.Fatal("expired append still holds admission")
		}
	})

	t.Run("post_read_checkbox_deadline", func(t *testing.T) {
		router, session := uploadRouteFixture(t, nil)
		var checks atomic.Int32
		session.bindTarget(fileUploadTarget{
			lifetime: t.Context(),
			checkLive: func(context.Context) error {
				if checks.Add(1) == 2 {
					return context.DeadlineExceeded
				}
				return nil
			},
		})
		res := uploadTestResponse(router, newUploadTestRequest(http.MethodPatch, "", "chunk"))
		var body map[string]any
		if err := json.Unmarshal(res.Body.Bytes(), &body); err != nil {
			t.Fatal(err)
		}
		_, errType, code, ok := errorEnvelope(body)
		if res.Code != http.StatusGatewayTimeout || !ok || errType != "TimeoutError" || code != "upload_timeout" {
			t.Fatalf("status=%d type=%q code=%q body=%s, want 504 TimeoutError/upload_timeout", res.Code, errType, code, res.Body)
		}
		session.mu.Lock()
		appending := session.appending
		session.mu.Unlock()
		if appending {
			t.Fatal("post-read checkBox timeout still holds admission")
		}
	})

	t.Run("run_copy_failure_mid_read_stays_409", func(t *testing.T) {
		router, session := uploadRouteFixture(t, nil)
		req := newUploadTestRequest(http.MethodPatch, "", "chunk")
		req.Body = errUploadBody{read: func([]byte) (int, error) {
			session.ReportCopyInFailure(errors.New("disk full"))
			return 0, os.ErrDeadlineExceeded
		}}
		res := uploadTestResponse(router, req)
		var body map[string]any
		if err := json.Unmarshal(res.Body.Bytes(), &body); err != nil {
			t.Fatal(err)
		}
		_, errType, code, ok := errorEnvelope(body)
		if res.Code != http.StatusConflict || !ok || errType != "ConflictError" || code != "upload_state_conflict" {
			t.Fatalf("status=%d type=%q code=%q body=%s, want 409 ConflictError/upload_state_conflict", res.Code, errType, code, res.Body)
		}
	})

	t.Run("request_context_canceled_stays_400", func(t *testing.T) {
		router, session := uploadRouteFixture(t, nil)
		ctx, cancel := context.WithCancel(t.Context())
		defer cancel()
		req := newUploadTestRequest(http.MethodPatch, "", "chunk").WithContext(ctx)
		req.Body = errUploadBody{read: func([]byte) (int, error) {
			cancel()
			return 0, context.Canceled
		}}
		res := uploadTestResponse(router, req)
		var body map[string]any
		if err := json.Unmarshal(res.Body.Bytes(), &body); err != nil {
			t.Fatal(err)
		}
		_, errType, code, ok := errorEnvelope(body)
		if res.Code != http.StatusBadRequest || !ok || errType != "InvalidArgumentError" || code != "incomplete_upload_chunk" {
			t.Fatalf("status=%d type=%q code=%q body=%s, want 400 InvalidArgumentError/incomplete_upload_chunk", res.Code, errType, code, res.Body)
		}
		session.mu.Lock()
		appending := session.appending
		session.mu.Unlock()
		if appending {
			t.Fatal("canceled append still holds admission")
		}
	})
}

func TestFileUploadCreateValidation(t *testing.T) {
	gin.SetMode(gin.TestMode)
	for _, tc := range []struct {
		name string
		body string
	}{
		{"empty_path", `{"path":""}`},
		{"nul_in_path", "{\"path\":\"/tmp/a\\u0000b\"}"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			called := false
			sessions := NewFileUploadSessions(t.Context(), func(context.Context, string, string, bool) (fileUploadTarget, error) {
				called = true
				return fileUploadTarget{}, nil
			})
			router := gin.New()
			sessions.Register(router.Group("/v1/boxes"))
			res := uploadTestResponse(router, newUploadCreateRequest("org", "user", "box", tc.body))
			if res.Code != http.StatusBadRequest || called {
				t.Fatalf("status=%d called=%t body=%s, want 400 without prepare", res.Code, called, res.Body)
			}
		})
	}
}

func TestFileUploadAppendHeaderValidation(t *testing.T) {
	t.Run("content_encoding_identity_accepted", func(t *testing.T) {
		router, _ := uploadRouteFixture(t, func(_ context.Context, r io.Reader) error {
			_, err := io.Copy(io.Discard, r)
			return err
		})
		req := newUploadTestRequest(http.MethodPatch, "", "hello")
		req.Header.Set("Content-Encoding", "Identity")
		res := uploadTestResponse(router, req)
		if res.Code != http.StatusNoContent || res.Header().Get(uploadOffsetHeader) != "5" {
			t.Fatalf("status=%d offset=%q body=%s, want 204/5", res.Code, res.Header().Get(uploadOffsetHeader), res.Body)
		}
	})

	t.Run("content_encoding_gzip_rejected", func(t *testing.T) {
		router, _ := uploadRouteFixture(t, nil)
		req := newUploadTestRequest(http.MethodPatch, "", "hello")
		req.Body = unreadUploadChunk{t: t}
		req.Header.Set("Content-Encoding", "gzip")
		res := uploadTestResponse(router, req)
		if res.Code != http.StatusUnsupportedMediaType || !strings.Contains(res.Body.String(), `"code":"invalid_media_type"`) {
			t.Fatalf("status=%d body=%s, want 415 invalid_media_type", res.Code, res.Body)
		}
	})

	for _, tc := range []struct {
		name          string
		contentLength int64
		transferEnc   []string
		wantStatus    int
		wantCode      string
	}{
		{"zero_length", 0, nil, http.StatusBadRequest, "invalid_argument"},
		{"negative_length", -1, nil, http.StatusBadRequest, "invalid_argument"},
		{"transfer_encoding_chunked", 5, []string{"chunked"}, http.StatusBadRequest, "invalid_argument"},
		{"exceeds_1mib", fileUploadChunkBytes + 1, nil, http.StatusRequestEntityTooLarge, "upload_chunk_too_large"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			router, _ := uploadRouteFixture(t, nil)
			req := newUploadTestRequest(http.MethodPatch, "", "x")
			req.Body = unreadUploadChunk{t: t}
			req.ContentLength = tc.contentLength
			req.TransferEncoding = tc.transferEnc
			res := uploadTestResponse(router, req)
			if res.Code != tc.wantStatus || !strings.Contains(res.Body.String(), `"code":"`+tc.wantCode+`"`) {
				t.Fatalf("status=%d body=%s, want %d %s", res.Code, res.Body, tc.wantStatus, tc.wantCode)
			}
		})
	}
}

func TestFileUploadCompleteValidationAndCheckBox(t *testing.T) {
	for _, tc := range []struct {
		name string
		body string
	}{
		{"zero_total_bytes", `{"total_bytes":0}`},
		{"invalid_json", `{"total_bytes":}`},
		{"oversized_metadata", `{"total_bytes":1}` + strings.Repeat(" ", uploadMetadataBytes)},
	} {
		t.Run(tc.name, func(t *testing.T) {
			router, _ := uploadRouteFixture(t, nil)
			res := uploadTestResponse(router, newUploadTestRequest(http.MethodPost, "/complete", tc.body))
			if res.Code != http.StatusBadRequest || !strings.Contains(res.Body.String(), `"code":"invalid_argument"`) {
				t.Fatalf("status=%d body=%s, want 400 invalid_argument", res.Code, res.Body)
			}
		})
	}

	t.Run("checkbox_failure_propagates", func(t *testing.T) {
		for _, failOnCall := range []int32{1, 2} {
			t.Run(fmt.Sprintf("call_%d", failOnCall), func(t *testing.T) {
				router, session := uploadRouteFixture(t, nil)
				var checks atomic.Int32
				session.bindTarget(fileUploadTarget{
					lifetime: t.Context(),
					checkLive: func(context.Context) error {
						if checks.Add(1) == failOnCall {
							return &boxlite.Error{Code: boxlite.ErrRpc, Message: "guest rpc failed"}
						}
						return nil
					},
				})
				res := uploadTestResponse(router, newUploadTestRequest(http.MethodPost, "/complete", `{"total_bytes":4}`))
				var body map[string]any
				if err := json.Unmarshal(res.Body.Bytes(), &body); err != nil {
					t.Fatal(err)
				}
				_, _, code, ok := errorEnvelope(body)
				if res.Code != http.StatusServiceUnavailable || !ok || code != "upstream_unavailable" || !strings.Contains(res.Body.String(), "guest rpc failed") {
					t.Fatalf("status=%d code=%q body=%s, want 503 upstream_unavailable", res.Code, code, res.Body)
				}
			})
		}
	})
}

func TestFileUploadCreateCheckpointErrors(t *testing.T) {
	gin.SetMode(gin.TestMode)
	for _, tc := range []struct {
		name       string
		err        error
		wantStatus int
		wantType   string
		wantCode   string
	}{
		{"invalid_argument", fmt.Errorf("checkpoint: %w", errdefs.ErrInvalidArgument), http.StatusBadRequest, "InvalidArgumentError", "invalid_argument"},
		{"conflict", fmt.Errorf("checkpoint: %w", errdefs.ErrConflict), http.StatusConflict, "InvalidStateError", "invalid_state"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			sessions := NewFileUploadSessions(t.Context(), func(context.Context, string, string, bool) (fileUploadTarget, error) {
				return fileUploadTarget{}, tc.err
			})
			router := gin.New()
			sessions.Register(router.Group("/v1/boxes"))
			res := uploadTestResponse(router, newUploadCreateRequest("org", "user", "box", `{"path":"/target"}`))
			var body map[string]any
			if err := json.Unmarshal(res.Body.Bytes(), &body); err != nil {
				t.Fatal(err)
			}
			_, errType, code, ok := errorEnvelope(body)
			if res.Code != tc.wantStatus || !ok || errType != tc.wantType || code != tc.wantCode {
				t.Fatalf("status=%d type=%q code=%q body=%s, want %d %s/%s", res.Code, errType, code, res.Body, tc.wantStatus, tc.wantType, tc.wantCode)
			}
		})
	}
}

func TestFileUploadExpireReclaimsTerminalSession(t *testing.T) {
	gin.SetMode(gin.TestMode)
	sessions := NewFileUploadSessions(t.Context(), nil)
	session := newFileUploadSession(t.Context(), uploadOwner{organization: "org", principal: "user", box: "box"}, nil)
	session.mu.Lock()
	session.state = uploadCompleted
	session.terminalAt = time.Now().Add(-fileUploadRetention - time.Second)
	session.mu.Unlock()
	sessions.mu.Lock()
	sessions.uploads["expired-id"] = session
	sessions.mu.Unlock()

	deadline := time.Now().Add(3 * time.Second)
	for {
		sessions.mu.Lock()
		_, exists := sessions.uploads["expired-id"]
		sessions.mu.Unlock()
		if !exists {
			return
		}
		if time.Now().After(deadline) {
			t.Fatal("expire() did not remove retained terminal session")
		}
		time.Sleep(25 * time.Millisecond)
	}
}

func TestFileUploadHeadStatusReturnsHeadersWithoutBody(t *testing.T) {
	router, session := uploadRouteFixture(t, func(_ context.Context, r io.Reader) error {
		_, err := io.Copy(io.Discard, r)
		return err
	})
	session.mu.Lock()
	session.offset = 42
	session.mu.Unlock()

	rec := uploadTestResponse(router, newUploadTestRequest(http.MethodHead, "", ""))
	if rec.Code != http.StatusOK {
		t.Fatalf("recorder status = %d, want 200: %s", rec.Code, rec.Body.String())
	}
	if rec.Header().Get("Cache-Control") != "no-store" {
		t.Fatalf("Cache-Control = %q, want no-store", rec.Header().Get("Cache-Control"))
	}
	if rec.Header().Get(uploadOffsetHeader) != "42" {
		t.Fatalf("Upload-Offset = %q, want 42", rec.Header().Get(uploadOffsetHeader))
	}
	if !strings.HasPrefix(rec.Header().Get("Content-Type"), "application/json") {
		t.Fatalf("Content-Type = %q, want application/json", rec.Header().Get("Content-Type"))
	}
	if rec.Body.Len() != 0 {
		t.Fatalf("recorder HEAD body = %q, want empty", rec.Body.String())
	}

	server := httptest.NewServer(router)
	defer server.Close()
	req, err := http.NewRequest(http.MethodHead, server.URL+testUploadPath, nil)
	if err != nil {
		t.Fatal(err)
	}
	req.Header.Set(uploadOrganizationHeader, "org")
	req.Header.Set(uploadPrincipalHeader, "user")
	resp, err := server.Client().Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	body, err := io.ReadAll(resp.Body)
	if err != nil {
		t.Fatal(err)
	}
	if resp.StatusCode != http.StatusOK || len(body) != 0 ||
		resp.Header.Get("Cache-Control") != "no-store" ||
		resp.Header.Get(uploadOffsetHeader) != "42" ||
		!strings.HasPrefix(resp.Header.Get("Content-Type"), "application/json") {
		t.Fatalf("server HEAD status=%d headers=%v body=%q", resp.StatusCode, resp.Header, body)
	}

	missing := uploadTestResponse(router, newUploadTestRequest(http.MethodHead, "-missing", ""))
	if missing.Code != http.StatusNotFound {
		t.Fatalf("missing HEAD status = %d, want 404", missing.Code)
	}
}
