// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package controllers

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"runtime"
	"strings"
	"time"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/gin-gonic/gin"
)

const (
	agentEventsRoute       = "/:boxId/agents/:agentId/events"
	agentEventWriterKey    = "boxlite.agentEventWriter"
	agentHeartbeatInterval = 20 * time.Second
	agentWriteTimeout      = 20 * time.Second
)

// PreserveAgentEventWriter keeps transport controls available through request logging.
func PreserveAgentEventWriter(ctx *gin.Context) {
	if ctx.FullPath() == "/v1/boxes"+agentEventsRoute {
		ctx.Set(agentEventWriterKey, ctx.Writer)
	}
}

func agentEventResponseController(ctx *gin.Context) *http.ResponseController {
	transport := http.ResponseWriter(ctx.Writer)
	if saved, ok := ctx.Get(agentEventWriterKey); ok {
		transport = saved.(http.ResponseWriter)
	}
	// Gin's Flush discards transport errors. Frame writes still go through ctx.Writer.
	if ginWriter, ok := transport.(interface{ Unwrap() http.ResponseWriter }); ok {
		transport = ginWriter.Unwrap()
	}
	return http.NewResponseController(transport)
}

// agentEvents holds the SDK handles for the lifetime of the subscription.
type agentEvents struct {
	stream boxlite.AgentEventStreamWithPresence
	box    *boxlite.Box
	agent  *boxlite.Agent
	turn   *boxlite.AgentTurn
}

type agentEventQuery struct {
	turnID *string
	after  *string
}

func readAgentEventQuery(r *http.Request) (agentEventQuery, error) {
	var result agentEventQuery
	values, err := url.ParseQuery(r.URL.RawQuery)
	if err != nil {
		return result, fmt.Errorf("invalid events query: %w", err)
	}
	turns, cursors := values["turn_id"], values["after"]
	if len(turns) > 1 {
		return result, errors.New("duplicate turn_id")
	}
	if len(cursors) > 1 {
		return result, errors.New("duplicate after")
	}
	if len(turns) == 1 {
		result.turnID = &turns[0]
	}
	if headers := r.Header.Values("Last-Event-ID"); len(headers) > 0 {
		cursor := headers[0]
		// Match the Rust REST handler's HeaderValue::to_str check.
		for i := 0; i < len(cursor); i++ {
			if b := cursor[i]; b != '\t' && (b < ' ' || b > '~') {
				return agentEventQuery{}, errors.New("invalid Last-Event-ID")
			}
		}
		result.after = &cursor
	} else if len(cursors) == 1 {
		result.after = &cursors[0]
	}
	return result, nil
}

type openAgentEvents func(context.Context, string, string, agentEventQuery) (*agentEvents, error)

func (lookup agentBoxLookup) openEvents(ctx context.Context, boxID, agentID string, query agentEventQuery) (*agentEvents, error) {
	box, agent, err := lookup.resolve(ctx, boxID, agentID)
	if err != nil {
		return nil, err
	}
	opened := &agentEvents{box: box, agent: agent}
	options := boxlite.AgentEventsOptionsWithPresence{After: query.after}
	if query.turnID != nil {
		opened.turn, err = agent.GetTurn(ctx, *query.turnID)
		if err == nil {
			opened.stream, err = opened.turn.EventsWithPresence(ctx, options)
		}
	} else {
		opened.stream, err = agent.EventsWithPresence(ctx, options)
	}
	if err != nil {
		return nil, err
	}
	return opened, nil
}

// Closing the HTTP stream releases its observer. Agent work continues.
func agentEventsHandler(shutdown context.Context, open openAgentEvents, heartbeatInterval, writeTimeout time.Duration) gin.HandlerFunc {
	return func(ctx *gin.Context) {
		query, err := readAgentEventQuery(ctx.Request)
		if err != nil {
			invalidAgentInput(ctx, err)
			return
		}
		streamCtx, cancel := context.WithCancel(ctx.Request.Context())
		stop := context.AfterFunc(shutdown, cancel)
		defer func() { stop(); cancel() }()

		opened, err := open(streamCtx, ctx.Param("boxId"), ctx.Param("agentId"), query)
		if err != nil {
			writeAgentError(ctx, err)
			return
		}
		defer runtime.KeepAlive(opened)
		defer opened.stream.Close()

		writer := agentEventResponseController(ctx)
		requestCtx := ctx.Request.Context()
		var terminalErr error
		writeStopped := make(chan struct{})
		shutdownWriteTimeout := min(writeTimeout, time.Second)
		stopWrite := context.AfterFunc(streamCtx, func() {
			defer close(writeStopped)
			_ = writer.SetWriteDeadline(time.Now().Add(shutdownWriteTimeout))
		})
		defer func() {
			if !stopWrite() {
				<-writeStopped
			}
			if requestCtx.Err() != nil {
				return
			}
			timeout := writeTimeout
			if err := streamCtx.Err(); err != nil {
				// Shutdown can race with EOF, a buffered event, or a write.
				terminalErr = err
				timeout = shutdownWriteTimeout
			}
			if terminalErr == nil || errors.Is(terminalErr, io.EOF) {
				return
			}
			if !ctx.Writer.Written() {
				ctx.Header("Content-Type", "")
				ctx.Header("Cache-Control", "")
				writeAgentError(ctx, terminalErr)
				return
			}
			_, body := agentError(terminalErr, ctx.GetHeader("X-Request-Id"))
			if data, err := json.Marshal(body); err == nil {
				_ = writeAgentFrame(requestCtx, ctx.Writer, writer, "event: error\ndata: "+string(data)+"\n\n", timeout)
			}
		}()
		if streamCtx.Err() != nil {
			return
		}
		if err := writer.SetWriteDeadline(time.Now().Add(writeTimeout)); err != nil {
			terminalErr = err
			return
		}
		ctx.Header("Content-Type", "text/event-stream")
		ctx.Header("Cache-Control", "no-cache")
		if err := writeAgentFrame(streamCtx, ctx.Writer, writer, ": connected\n\n", writeTimeout); err != nil {
			if !ctx.Writer.Written() {
				terminalErr = err
			}
			return
		}

		for streamCtx.Err() == nil {
			readCtx, stopRead := context.WithTimeout(streamCtx, heartbeatInterval)
			event, readErr := opened.stream.Next(readCtx)
			readTimedOut := errors.Is(readCtx.Err(), context.DeadlineExceeded)
			stopRead()

			var frame string
			if readTimedOut && errors.Is(readErr, context.DeadlineExceeded) {
				frame = ": heartbeat\n\n"
			} else if readErr != nil {
				terminalErr = readErr
				return
			} else {
				frame, terminalErr = agentEventFrame(event)
				if terminalErr != nil {
					return
				}
			}
			if err := writeAgentFrame(streamCtx, ctx.Writer, writer, frame, writeTimeout); err != nil {
				return
			}
		}
	}
}

func writeAgentFrame(ctx context.Context, w http.ResponseWriter, controller *http.ResponseController, frame string, timeout time.Duration) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	if err := controller.SetWriteDeadline(time.Now().Add(timeout)); err != nil {
		return err
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	if _, err := io.WriteString(w, frame); err != nil {
		return err
	}
	if err := controller.Flush(); err != nil {
		return err
	}
	// An idle subscription may outlive the preceding frame's write deadline.
	return controller.SetWriteDeadline(time.Time{})
}

func agentEventFrame(event *boxlite.AgentEventWithPresence) (string, error) {
	if event == nil || event.Cursor != nil && strings.ContainsAny(*event.Cursor, "\r\n\x00") {
		return "", fmt.Errorf("invalid agent event cursor")
	}
	data, err := json.Marshal(struct {
		Cursor  *string         `json:"cursor"`
		AgentID string          `json:"agent_id"`
		TurnID  *string         `json:"turn_id"`
		Kind    string          `json:"kind"`
		Data    json.RawMessage `json:"data"`
	}{event.Cursor, event.AgentID, event.TurnID, event.Kind, event.Data})
	if err != nil {
		return "", err
	}
	id := ""
	if event.Cursor != nil {
		id = "id: " + *event.Cursor + "\n"
	}
	return id + "event: agent\ndata: " + string(data) + "\n\n", nil
}
