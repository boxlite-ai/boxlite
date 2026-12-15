// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: Apache-2.0

package proxy

import (
	"bufio"
	"bytes"
	"encoding/json"
	"errors"
	"io"
	"log/slog"
	"net"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"
)

type connectResponseWriter struct {
	http.ResponseWriter
	conn net.Conn
}

func (w *connectResponseWriter) Hijack() (net.Conn, *bufio.ReadWriter, error) {
	return w.conn, bufio.NewReadWriter(bufio.NewReader(w.conn), bufio.NewWriter(w.conn)), nil
}

func TestAcceptConnectWritesHandshake(t *testing.T) {
	server, client := net.Pipe()
	defer client.Close()
	result := make(chan net.Conn, 1)
	go func() {
		conn, err := AcceptConnect(&connectResponseWriter{ResponseWriter: httptest.NewRecorder(), conn: server})
		if err == nil {
			result <- conn
		}
	}()

	if err := client.SetReadDeadline(time.Now().Add(time.Second)); err != nil {
		t.Fatal(err)
	}
	response, err := bufio.NewReader(client).ReadString('\n')
	if err != nil {
		t.Fatal(err)
	}
	if strings.TrimSpace(response) != "HTTP/1.1 200 Connection Established" {
		t.Fatalf("response = %q", response)
	}
	conn := <-result
	conn.Close()
}

func TestAcceptConnectRejectsUnsupportedWriter(t *testing.T) {
	recorder := httptest.NewRecorder()
	if _, err := AcceptConnect(recorder); err == nil {
		t.Fatal("expected hijacking error")
	}
	if got := recorder.Result().Header.Get("X-BoxLite-Error-Code"); got != "internal" {
		t.Fatalf("CONNECT refusal header = %q", got)
	}
	if recorder.Code != http.StatusInternalServerError {
		t.Fatalf("status = %d", recorder.Code)
	}
}

func TestConnectTransportFailure(t *testing.T) {
	for _, stage := range []string{"hijack", "write", "flush"} {
		t.Run(stage, func(t *testing.T) {
			var output bytes.Buffer
			previous := slog.Default()
			slog.SetDefault(slog.New(slog.NewJSONHandler(&output, nil)))
			t.Cleanup(func() { slog.SetDefault(previous) })
			response := httptest.NewRecorder()
			conn := &failedConnectStream{}
			writer := &failedConnectWriter{ResponseWriter: response, stage: stage, conn: conn}
			if accepted, err := AcceptConnect(writer); accepted != nil || !errors.Is(err, io.ErrClosedPipe) {
				t.Fatalf("CONNECT returned %v, %v", accepted, err)
			}
			if writer.wroteStatus || response.Body.Len() != 0 || conn.closed != (stage != "hijack") {
				t.Fatalf("unexpected response or stream state: wrote status=%t body=%q closed=%t", writer.wroteStatus, response.Body, conn.closed)
			}
			var event struct {
				Message   string `json:"msg"`
				Operation string `json:"operation"`
				Status    *int   `json:"status"`
				Error     string `json:"error"`
			}
			if err := json.Unmarshal(output.Bytes(), &event); err != nil {
				t.Fatalf("expected one transport failure event, got %q: %v", output.String(), err)
			}
			if event.Message != "CONNECT transport failure" || event.Operation != stage || event.Status != nil || event.Error == "" {
				t.Fatalf("unexpected transport event: %s", output.String())
			}
		})
	}
}

type failedConnectWriter struct {
	http.ResponseWriter
	stage       string
	conn        *failedConnectStream
	wroteStatus bool
}

func (w *failedConnectWriter) WriteHeader(status int) {
	w.wroteStatus = true
	w.ResponseWriter.WriteHeader(status)
}

func (w *failedConnectWriter) Hijack() (net.Conn, *bufio.ReadWriter, error) {
	if w.stage == "hijack" {
		return nil, nil, io.ErrClosedPipe
	}
	size := 128
	if w.stage == "write" {
		size = 16
	}
	return w.conn, bufio.NewReadWriter(bufio.NewReader(w.conn), bufio.NewWriterSize(w.conn, size)), nil
}

type failedConnectStream struct {
	net.Conn
	closed bool
}

func (*failedConnectStream) Write([]byte) (int, error) { return 0, io.ErrClosedPipe }

func (c *failedConnectStream) Close() error {
	c.closed = true
	return nil
}
