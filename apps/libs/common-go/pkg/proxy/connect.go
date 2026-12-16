// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: Apache-2.0

package proxy

import (
	"fmt"
	"log/slog"
	"net"
	"net/http"

	common_errors "github.com/boxlite-ai/common-go/pkg/errors"
)

// WriteConnectError identifies a refused handshake before the tunnel opens.
func WriteConnectError(writer http.ResponseWriter, failure *common_errors.CustomError) {
	writer.Header().Set("X-BoxLite-Error-Code", failure.Code)
	common_errors.WriteError(writer, failure)
}

// AcceptConnect takes ownership of an HTTP CONNECT response and returns its raw stream.
func AcceptConnect(writer http.ResponseWriter) (net.Conn, error) {
	hijacker, ok := writer.(http.Hijacker)
	if !ok {
		failure := &common_errors.CustomError{StatusCode: http.StatusInternalServerError, Message: "connection hijacking unavailable", Code: "internal"}
		WriteConnectError(writer, failure)
		return nil, failure
	}

	conn, buffered, err := hijacker.Hijack()
	if err != nil {
		return nil, connectTransportFailure("hijack", err)
	}
	if _, err := buffered.WriteString("HTTP/1.1 200 Connection Established\r\n\r\n"); err != nil {
		conn.Close()
		return nil, connectTransportFailure("write", err)
	}
	if err := buffered.Flush(); err != nil {
		conn.Close()
		return nil, connectTransportFailure("flush", err)
	}

	return NewBufferedConn(conn, buffered.Reader), nil
}

func connectTransportFailure(operation string, err error) error {
	slog.Warn("CONNECT transport failure", "operation", operation, "error", err)
	return fmt.Errorf("%s CONNECT handshake: %w", operation, err)
}
