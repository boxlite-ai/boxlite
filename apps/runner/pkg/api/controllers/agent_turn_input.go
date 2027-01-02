// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package controllers

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"slices"
	"time"
	"unicode/utf8"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/gin-gonic/gin"
)

const maxAgentJSONBodyBytes = 2 << 20

func limitAgentJSONBody(ctx *gin.Context) {
	if ctx.Request.Method != http.MethodPost {
		return
	}
	if ctx.Request.ContentLength > maxAgentJSONBodyBytes {
		ctx.Abort()
		invalidAgentInput(ctx, &http.MaxBytesError{Limit: maxAgentJSONBodyBytes})
		return
	}
	ctx.Request.Body = http.MaxBytesReader(ctx.Writer, ctx.Request.Body, maxAgentJSONBodyBytes)
}

// HTTP/1 can drain unread bodies both when writing headers and when finishing
// the request. Closing the connection and expiring reads bound both paths.
func closeUnreadAgentBody(ctx *gin.Context) {
	if ctx.Request.ProtoMajor == 1 && ctx.Request.ContentLength != 0 {
		ctx.Header("Connection", "close")
		_ = agentResponseController(ctx).SetReadDeadline(time.Now())
	}
}

func agentJSONReadError(err error, message string) error {
	var limit *http.MaxBytesError
	if errors.As(err, &limit) {
		return err
	}
	return errors.New(message)
}

func isTruncatedJSONError(err error) bool {
	if errors.Is(err, io.EOF) || errors.Is(err, io.ErrUnexpectedEOF) {
		return true
	}
	var syntax *json.SyntaxError
	return errors.As(err, &syntax) && syntax.Error() == "unexpected end of JSON input"
}

func agentJSONObjectError(err error, message string) error {
	if isTruncatedJSONError(err) {
		message = "incomplete JSON object"
	}
	return agentJSONReadError(err, message)
}

// Read only the declared keys. Keep arbitrary JSON payloads as bytes so
// numbers and nested fields survive the trip to the SDK.
func readAgentObject(r io.Reader, keys ...string) (map[string]json.RawMessage, error) {
	dec := json.NewDecoder(r)
	if token, err := dec.Token(); err != nil || token != json.Delim('{') {
		return nil, agentJSONReadError(err, "expected a JSON object")
	}
	fields := make(map[string]json.RawMessage, len(keys))
	for dec.More() {
		token, err := dec.Token()
		key, ok := token.(string)
		if err != nil || !ok || !slices.Contains(keys, key) || fields[key] != nil {
			return nil, agentJSONObjectError(err, "unexpected or duplicate field")
		}
		var value json.RawMessage
		if err := dec.Decode(&value); err != nil || !utf8.Valid(value) {
			return nil, agentJSONObjectError(err, "invalid JSON value")
		}
		fields[key] = value
	}
	if token, err := dec.Token(); err != nil || token != json.Delim('}') {
		return nil, agentJSONReadError(err, "incomplete JSON object")
	}
	if _, err := dec.Token(); err != io.EOF {
		return nil, agentJSONReadError(err, "unexpected trailing JSON")
	}
	return fields, nil
}

func requiredAgentField[T string | bool](fields map[string]json.RawMessage, key string) (T, error) {
	var value T
	raw := fields[key]
	if raw == nil || bytes.Equal(raw, []byte("null")) || json.Unmarshal(raw, &value) != nil {
		return value, fmt.Errorf("missing or invalid %s", key)
	}
	return value, nil
}

func readAgentSend(r io.Reader) (string, boxlite.AgentSendOptions, error) {
	var options boxlite.AgentSendOptions
	body, err := readAgentObject(r, "text", "options")
	if err != nil {
		return "", options, err
	}
	text, err := requiredAgentField[string](body, "text")
	if err != nil || body["options"] == nil {
		return text, options, err
	}
	fields, err := readAgentObject(bytes.NewReader(body["options"]), "mode", "data", "model", "reasoning")
	if err != nil {
		return "", options, err
	}
	if fields["mode"] != nil {
		mode, err := requiredAgentField[string](fields, "mode")
		if err != nil || (mode != string(boxlite.AgentSendQueue) && mode != string(boxlite.AgentSendReject)) {
			return "", options, errors.New("mode must be queue or reject")
		}
		options.Mode = boxlite.AgentSendMode(mode)
	}
	options.Data = fields["data"]
	for key, target := range map[string]*string{"model": &options.Model, "reasoning": &options.Reasoning} {
		if fields[key] == nil {
			continue
		}
		if *target, err = requiredAgentField[string](fields, key); err != nil || *target == "" {
			return "", options, fmt.Errorf("%s must be a non-empty string", key)
		}
	}
	return text, options, nil
}

func readAgentResponse(r io.Reader) (boxlite.AgentResponse, error) {
	body, err := readAgentObject(r, "response")
	if err != nil {
		return nil, err
	}
	fields, err := readAgentObject(bytes.NewReader(body["response"]), "type", "text", "data", "approved")
	if err != nil {
		return nil, err
	}
	kind, err := requiredAgentField[string](fields, "type")
	if err != nil {
		return nil, err
	}
	switch kind {
	case "answer":
		text, err := requiredAgentField[string](fields, "text")
		if err != nil || fields["approved"] != nil {
			return nil, errors.New("invalid answer response")
		}
		return boxlite.AgentAnswer{Text: text, Data: fields["data"]}, nil
	case "permission":
		approved, err := requiredAgentField[bool](fields, "approved")
		if err != nil || fields["text"] != nil || fields["data"] != nil {
			return nil, errors.New("invalid permission response")
		}
		return boxlite.AgentPermissionResponse{Approved: approved}, nil
	default:
		return nil, errors.New("response type must be answer or permission")
	}
}
