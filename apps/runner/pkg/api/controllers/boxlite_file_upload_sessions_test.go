package controllers

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"
	"unicode/utf8"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/gin-gonic/gin"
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

func uploadRouteFixture(t *testing.T, copyIn func(context.Context, io.Reader) error) (*gin.Engine, *fileUploadSession) {
	t.Helper()
	gin.SetMode(gin.TestMode)
	sessions := NewFileUploadSessions(t.Context(), nil)
	session := newFileUploadSession(t.Context(), uploadOwner{organization: "org", principal: "user", box: "box"}, copyIn)
	sessions.mu.Lock()
	sessions.uploads["upload"] = session
	sessions.mu.Unlock()
	router := gin.New()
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

func TestFileUploadSessionCompletesOneOrderedStream(t *testing.T) {
	gin.SetMode(gin.TestMode)
	copied := make(chan string, 1)
	sessions := NewFileUploadSessions(t.Context(), func(_ context.Context, box, path string, overwrite bool) (func(context.Context, io.Reader) error, error) {
		if box != "box" || path != "/target" || overwrite {
			t.Fatalf("unexpected preparation: box=%q path=%q overwrite=%t", box, path, overwrite)
		}
		return func(_ context.Context, body io.Reader) error {
			data, err := io.ReadAll(body)
			copied <- string(data)
			return err
		}, nil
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
			req.Header.Set("Content-Type", "application/octet-stream")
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

func TestFileUploadSlotsApplyBackpressureAndCancelWorker(t *testing.T) {
	drain := make(chan struct{})
	copyStopped := make(chan error, 1)
	session := newFileUploadSession(t.Context(), uploadOwner{}, func(ctx context.Context, body io.Reader) error {
		select {
		case <-drain:
		case <-ctx.Done():
		}
		_, err := io.Copy(io.Discard, body)
		copyStopped <- err
		return err
	})
	for offset := range fileUploadSlots {
		if err := session.beginAppend(t.Context(), uint64(offset)); err != nil {
			t.Fatal(err)
		}
		if _, err := session.finishAppend(t.Context(), []byte{1}); err != nil {
			t.Fatal(err)
		}
	}

	ctx, cancel := context.WithTimeout(t.Context(), 25*time.Millisecond)
	defer cancel()
	if err := session.beginAppend(ctx, fileUploadSlots); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("fifth chunk admission: %v, want a timeout while the worker is stalled", err)
	}
	if err := session.abort(); err != nil {
		t.Fatal(err)
	}
	select {
	case err := <-copyStopped:
		if !errors.Is(err, errUploadCancelled) {
			t.Fatalf("worker stopped with %v, want cancellation", err)
		}
	case <-time.After(time.Second):
		t.Fatal("worker did not wake when the upload was cancelled")
	}
}

func TestFileUploadSessionShutdownFailsCompletion(t *testing.T) {
	parent, shutdown := context.WithCancel(t.Context())
	defer shutdown()
	extractionDrained := make(chan struct{})
	releaseExtractor := make(chan struct{})
	defer close(releaseExtractor)
	session := newFileUploadSession(parent, uploadOwner{}, func(_ context.Context, body io.Reader) error {
		if _, err := io.Copy(io.Discard, body); err != nil {
			return err
		}
		close(extractionDrained)
		<-releaseExtractor
		return nil
	})
	if err := session.beginAppend(t.Context(), 0); err != nil {
		t.Fatal(err)
	}
	if _, err := session.finishAppend(t.Context(), []byte("data")); err != nil {
		t.Fatal(err)
	}
	result := make(chan error, 1)
	go func() { result <- session.complete(t.Context(), 4) }()
	select {
	case <-extractionDrained:
	case <-time.After(time.Second):
		t.Fatal("extraction did not reach EOF")
	}
	shutdown()
	select {
	case err := <-result:
		if err == nil {
			t.Fatal("completion reported success without the extractor's result")
		}
	case <-time.After(time.Second):
		t.Fatal("completion did not wake on shutdown")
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
	router, session := uploadRouteFixture(t, nil)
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
	if response.StatusCode != http.StatusBadRequest || !response.Close {
		t.Fatalf("incomplete HTTP/1 request should close after its response: status=%d close=%t", response.StatusCode, response.Close)
	}
	requireUploadStatus(t, router, "cancelled", "upload_state_conflict")
	session.mu.Lock()
	defer session.mu.Unlock()
	if session.appending {
		t.Fatal("cancelled append still holds admission")
	}
}
