// Copyright 2025 BoxLite AI (originally Daytona Platforms Inc.)
// Modified by BoxLite AI, 2025-2026
// SPDX-License-Identifier: Apache-2.0

package errors

import (
	"bytes"
	"encoding/json"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/gin-gonic/gin"
)

// Recovery must hand http.ErrAbortHandler back to net/http. If it swallows the
// panic (as it used to), net/http finishes the response cleanly and a client
// reading a half-written streaming body sees a clean EOF — indistinguishable
// from a whole body. Severing the connection is the only way to say "this is
// not the whole thing".
func TestRecoveryRepanicsErrAbortHandler(t *testing.T) {
	gin.SetMode(gin.ReleaseMode)
	r := gin.New()
	r.Use(Recovery())
	r.GET("/abort", func(c *gin.Context) {
		c.Header("Content-Type", "application/x-tar")
		// Enough to exceed net/http's 2 KiB auto-buffer so the response is
		// chunked and the abort severs a body already on the wire.
		_, _ = c.Writer.Write(make([]byte, 64*1024))
		c.Writer.Flush()
		panic(http.ErrAbortHandler)
	})

	srv := httptest.NewServer(r)
	defer srv.Close()

	resp, err := http.Get(srv.URL + "/abort")
	if err != nil {
		// Connection reset before a response completed is the transport signal.
		return
	}
	defer resp.Body.Close()

	_, readErr := io.ReadAll(resp.Body)
	if readErr == nil {
		t.Fatalf("Recovery() swallowed http.ErrAbortHandler: client read a clean body")
	}
}

func TestErrorMiddlewareLogLevelsAndStructuredFields(t *testing.T) {
	gin.SetMode(gin.ReleaseMode)

	tests := []struct {
		name      string
		err       error
		wantCode  int
		wantLevel string
		wantMsg   string
		wantErrCd string
		wantBoxID string
	}{
		{
			name: "403 logs at WARN with code and box_id",
			err: &CustomError{
				StatusCode: http.StatusForbidden,
				Code:       "insufficient_balance",
				Message:    "Insufficient balance",
				BoxID:      "box-403",
			},
			wantCode:  http.StatusForbidden,
			wantLevel: "WARN",
			wantMsg:   "API ERROR",
			wantErrCd: "insufficient_balance",
			wantBoxID: "box-403",
		},
		{
			name: "409 logs at WARN with code and box_id",
			err: &CustomError{
				StatusCode: http.StatusConflict,
				Code:       "box_not_running",
				Message:    "Box is not running",
				BoxID:      "box-409",
			},
			wantCode:  http.StatusConflict,
			wantLevel: "WARN",
			wantMsg:   "API ERROR",
			wantErrCd: "box_not_running",
			wantBoxID: "box-409",
		},
		{
			name: "400 logs at WARN with code and box_id",
			err: &CustomError{
				StatusCode: http.StatusBadRequest,
				Code:       "invalid_argument",
				Message:    "Invalid parameter",
				BoxID:      "box-400",
			},
			wantCode:  http.StatusBadRequest,
			wantLevel: "WARN",
			wantMsg:   "API ERROR",
			wantErrCd: "invalid_argument",
			wantBoxID: "box-400",
		},
		{
			name: "500 logs at ERROR with Internal Server Error, code, and box_id",
			err: &CustomError{
				StatusCode: http.StatusInternalServerError,
				Code:       "internal",
				Message:    "Unexpected failure",
				BoxID:      "box-500",
			},
			wantCode:  http.StatusInternalServerError,
			wantLevel: "ERROR",
			wantMsg:   "Internal Server Error",
			wantErrCd: "internal",
			wantBoxID: "box-500",
		},
		{
			name: "503 logs at ERROR with API ERROR, code, and box_id",
			err: &CustomError{
				StatusCode: http.StatusServiceUnavailable,
				Code:       "engine_unavailable",
				Message:    "Runner unavailable",
				BoxID:      "box-503",
			},
			wantCode:  http.StatusServiceUnavailable,
			wantLevel: "ERROR",
			wantMsg:   "API ERROR",
			wantErrCd: "engine_unavailable",
			wantBoxID: "box-503",
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			var buf bytes.Buffer
			prev := slog.Default()
			slog.SetDefault(slog.New(slog.NewJSONHandler(&buf, nil)))
			t.Cleanup(func() { slog.SetDefault(prev) })

			router := gin.New()
			router.Use(NewErrorMiddleware(nil))
			router.GET("/test", func(c *gin.Context) {
				_ = c.Error(tt.err)
			})

			rec := httptest.NewRecorder()
			req := httptest.NewRequest(http.MethodGet, "/test", nil)
			router.ServeHTTP(rec, req)

			if rec.Code != tt.wantCode {
				t.Fatalf("HTTP status = %d, want %d", rec.Code, tt.wantCode)
			}

			lines := strings.Split(strings.TrimSpace(buf.String()), "\n")
			if len(lines) != 1 || lines[0] == "" {
				t.Fatalf("expected 1 log line, got %d: %q", len(lines), buf.String())
			}

			var record map[string]any
			if err := json.Unmarshal([]byte(lines[0]), &record); err != nil {
				t.Fatalf("unmarshal log %q: %v", lines[0], err)
			}
			if record["level"] != tt.wantLevel {
				t.Errorf("log level = %v, want %q; full log: %s", record["level"], tt.wantLevel, lines[0])
			}
			if record["msg"] != tt.wantMsg {
				t.Errorf("log msg = %v, want %q; full log: %s", record["msg"], tt.wantMsg, lines[0])
			}
			if record["code"] != tt.wantErrCd {
				t.Errorf("log code = %v, want %q; full log: %s", record["code"], tt.wantErrCd, lines[0])
			}
			if record["box_id"] != tt.wantBoxID {
				t.Errorf("log box_id = %v, want %q; full log: %s", record["box_id"], tt.wantBoxID, lines[0])
			}
		})
	}
}
