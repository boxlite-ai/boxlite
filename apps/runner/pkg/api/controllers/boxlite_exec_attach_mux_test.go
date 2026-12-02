// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

package controllers

import (
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/gin-gonic/gin"
	"github.com/gorilla/websocket"
)

func TestAttachMuxSharesConnectionAndRoutesExecutionChannels(t *testing.T) {
	first := newStubAttachExec()
	second := newStubAttachExec()
	cleanupFirst := withStubExec(t, "exec-mux-1", first)
	defer cleanupFirst()
	cleanupSecond := withStubExec(t, "exec-mux-2", second)
	defer cleanupSecond()
	gin.SetMode(gin.TestMode)
	router := gin.New()
	router.GET("/v1/attach-mux", BoxliteExecAttachMux)
	server := httptest.NewServer(router)
	defer server.Close()
	dialer := *websocket.DefaultDialer
	dialer.HandshakeTimeout = 3 * time.Second
	dialer.Subprotocols = []string{attachMuxProtocol}
	conn, response, err := dialer.Dial(strings.Replace(server.URL, "http://", "ws://", 1)+"/v1/attach-mux", nil)
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	if got := response.Header.Get("Sec-WebSocket-Protocol"); got != attachMuxProtocol {
		t.Fatalf("mux subprotocol = %q, want %q", got, attachMuxProtocol)
	}
	for _, value := range []muxWire{
		{Type: "attach", ChannelID: "channel-1", BoxID: "box", ExecID: "exec-mux-1"},
		{Type: "attach", ChannelID: "channel-2", BoxID: "box", ExecID: "exec-mux-2"},
	} {
		if err := conn.WriteJSON(value); err != nil {
			t.Fatal(err)
		}
	}
	accepted := map[string]bool{}
	for len(accepted) < 2 {
		_ = conn.SetReadDeadline(time.Now().Add(3 * time.Second))
		var value muxWire
		if err := conn.ReadJSON(&value); err != nil {
			t.Fatalf("read attach acceptance: %v", err)
		}
		if value.Type == "accepted" {
			accepted[value.ChannelID] = true
		}
	}
	if _, err := first.stdoutW.Write([]byte("first")); err != nil {
		t.Fatal(err)
	}
	if _, err := second.stdoutW.Write([]byte("second")); err != nil {
		t.Fatal(err)
	}
	close(first.done)
	close(second.done)

	outputs := map[string]int{}
	exits := map[string]bool{}
	for len(outputs) < 2 || len(exits) < 2 {
		_ = conn.SetReadDeadline(time.Now().Add(3 * time.Second))
		var value muxWire
		if err := conn.ReadJSON(&value); err != nil {
			t.Fatalf("read mux result: %v (accepted=%v outputs=%v exits=%v)", err, accepted, outputs, exits)
		}
		switch value.Type {
		case "accepted":
			accepted[value.ChannelID] = true
		case "output":
			outputs[value.ChannelID]++
			if value.Channel != 1 {
				t.Fatalf("unexpected output channel: %+v", value)
			}
		case "exit":
			exits[value.ChannelID] = true
		case "close":
			if err := conn.WriteJSON(muxWire{Type: "close", ChannelID: value.ChannelID}); err != nil {
				t.Fatal(err)
			}
		}
	}
	if !accepted["channel-1"] || !accepted["channel-2"] {
		t.Fatalf("channels not accepted: %v", accepted)
	}
	if !exits["channel-1"] || !exits["channel-2"] {
		t.Fatalf("channels did not exit independently: %v", exits)
	}
}
