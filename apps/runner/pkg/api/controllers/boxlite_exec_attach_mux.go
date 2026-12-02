// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

package controllers

import (
	"encoding/base64"
	"encoding/json"
	"fmt"
	"sync"
	"time"

	"github.com/boxlite-ai/runner/internal/timing"
	"github.com/gin-gonic/gin"
	"github.com/gorilla/websocket"
)

const attachMuxProtocol = "boxlite-attach-mux-v1"

type muxWire struct {
	Type      string          `json:"type"`
	ChannelID string          `json:"channel_id"`
	BoxID     string          `json:"box_id,omitempty"`
	ExecID    string          `json:"execution_id,omitempty"`
	Channel   byte            `json:"channel,omitempty"`
	Data      string          `json:"data,omitempty"`
	Control   json.RawMessage `json:"control,omitempty"`
	ExitCode  int             `json:"exit_code,omitempty"`
	Message   string          `json:"message,omitempty"`
}

type muxConn struct {
	conn     *websocket.Conn
	writeMu  sync.Mutex
	mu       sync.Mutex
	channels map[string]*muxVirtualConn
}

func (c *muxConn) send(value muxWire) error {
	c.writeMu.Lock()
	defer c.writeMu.Unlock()
	return c.conn.WriteJSON(value)
}

func (c *muxConn) closeChannel(id string) {
	c.mu.Lock()
	channel := c.channels[id]
	delete(c.channels, id)
	c.mu.Unlock()
	if channel != nil {
		channel.closeOnce.Do(func() { close(channel.done) })
	}
}

func (c *muxConn) closeAll() {
	c.mu.Lock()
	channels := c.channels
	c.channels = make(map[string]*muxVirtualConn)
	c.mu.Unlock()
	for id := range channels {
		c.closeChannel(id)
	}
}

func (c *muxConn) readLoop(ctx *gin.Context) {
	defer c.closeAll()
	defer c.conn.Close()
	for {
		var value muxWire
		if err := c.conn.ReadJSON(&value); err != nil {
			return
		}
		if value.Type == "attach" {
			go c.attach(ctx, value)
			continue
		}
		c.mu.Lock()
		channel := c.channels[value.ChannelID]
		c.mu.Unlock()
		if channel == nil {
			continue
		}
		if value.Type == "close" {
			c.closeChannel(value.ChannelID)
			continue
		}
		channel.incoming <- value
	}
}

func (c *muxConn) attach(ctx *gin.Context, value muxWire) {
	target, err := resolveAttachExec(ctx, value.ExecID, value.BoxID)
	if err != nil {
		_ = c.send(muxWire{Type: "error", ChannelID: value.ChannelID, Message: err.Error()})
		_ = c.send(muxWire{Type: "close", ChannelID: value.ChannelID})
		return
	}
	if !target.MarkConnected() {
		_ = c.send(muxWire{Type: "error", ChannelID: value.ChannelID, Message: "execution already attached"})
		_ = c.send(muxWire{Type: "close", ChannelID: value.ChannelID})
		return
	}
	channel := &muxVirtualConn{parent: c, id: value.ChannelID, incoming: make(chan muxWire, 256), done: make(chan struct{})}
	c.mu.Lock()
	c.channels[value.ChannelID] = channel
	c.mu.Unlock()
	if err := c.send(muxWire{Type: "accepted", ChannelID: value.ChannelID}); err != nil {
		c.closeChannel(value.ChannelID)
		target.MarkDisconnected()
		return
	}
	runAttachLoop(ctx.Request.Context(), channel, target, value.BoxID, value.ExecID, timing.IDs{BoxID: value.BoxID, ExecID: value.ExecID})
}

type muxVirtualConn struct {
	parent    *muxConn
	id        string
	incoming  chan muxWire
	closeOnce sync.Once
	done      chan struct{}
	deadline  time.Time
	pong      func(string) error
}

func (c *muxVirtualConn) SetReadLimit(_ int64) {}

func (c *muxVirtualConn) SetReadDeadline(value time.Time) error {
	c.deadline = value
	return nil
}

func (c *muxVirtualConn) SetPongHandler(handler func(string) error) {
	c.pong = handler
}

func (c *muxVirtualConn) SetWriteDeadline(_ time.Time) error { return nil }

func (c *muxVirtualConn) ReadMessage() (int, []byte, error) {
	var timeout <-chan time.Time
	if !c.deadline.IsZero() {
		timeout = time.After(time.Until(c.deadline))
	}
	select {
	case <-c.done:
		return websocket.CloseMessage, nil, &websocket.CloseError{Code: websocket.CloseNormalClosure}
	case value, ok := <-c.incoming:
		if !ok || value.Type == "close" {
			return websocket.CloseMessage, nil, &websocket.CloseError{Code: websocket.CloseNormalClosure}
		}
		switch value.Type {
		case "stdin":
			data, err := base64.StdEncoding.DecodeString(value.Data)
			return websocket.BinaryMessage, data, err
		case "control":
			return websocket.TextMessage, value.Control, nil
		case "error":
			return websocket.TextMessage, []byte(fmt.Sprintf(`{"type":"error","message":%q}`, value.Message)), nil
		case "exit":
			return websocket.TextMessage, []byte(fmt.Sprintf(`{"type":"exit","exit_code":%d}`, value.ExitCode)), nil
		}
		return 0, nil, fmt.Errorf("unsupported mux message %q", value.Type)
	case <-timeout:
		return 0, nil, fmt.Errorf("mux read deadline exceeded")
	}
}

func (c *muxVirtualConn) WriteMessage(messageType int, data []byte) error {
	switch messageType {
	case websocket.BinaryMessage:
		if len(data) == 0 {
			return fmt.Errorf("mux output is missing its channel")
		}
		return c.parent.send(muxWire{
			Type:      "output",
			ChannelID: c.id,
			Channel:   data[0],
			Data:      base64.StdEncoding.EncodeToString(data[1:]),
		})
	case websocket.TextMessage:
		var value map[string]any
		if err := json.Unmarshal(data, &value); err != nil {
			return err
		}
		if value["type"] == "exit" {
			code, _ := value["exit_code"].(float64)
			return c.parent.send(muxWire{Type: "exit", ChannelID: c.id, ExitCode: int(code)})
		}
		if value["type"] == "error" {
			message, _ := value["message"].(string)
			return c.parent.send(muxWire{Type: "error", ChannelID: c.id, Message: message})
		}
		return c.parent.send(muxWire{Type: "control", ChannelID: c.id, Control: data})
	default:
		return fmt.Errorf("unsupported mux frame %d", messageType)
	}
}

func (c *muxVirtualConn) WriteControl(messageType int, data []byte, deadline time.Time) error {
	if messageType == websocket.CloseMessage {
		return c.parent.send(muxWire{Type: "close", ChannelID: c.id})
	}
	c.parent.writeMu.Lock()
	defer c.parent.writeMu.Unlock()
	return c.parent.conn.WriteControl(messageType, data, deadline)
}

func (c *muxVirtualConn) Close() error {
	c.parent.closeChannel(c.id)
	return nil
}

func BoxliteExecAttachMux(ctx *gin.Context) {
	conn, err := attachUpgrader.Upgrade(ctx.Writer, ctx.Request, nil)
	if err != nil {
		return
	}
	conn.SetReadLimit(maxAttachFrameBytes)
	shared := &muxConn{conn: conn, channels: make(map[string]*muxVirtualConn)}
	shared.readLoop(ctx)
}
