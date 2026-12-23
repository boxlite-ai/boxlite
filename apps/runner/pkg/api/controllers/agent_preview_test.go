// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
package controllers

import (
	"github.com/gin-gonic/gin"
	"testing"
)

func TestAgentPreviewPendingBeforeQueue(t *testing.T) {
	queue := []map[string]any{{"id": "later"}}
	pending := gin.H{"id": "active", "status": "waiting_input", "requests": []gin.H{{"id": "approval"}}}
	if s := sessionStatus(pending, queue); s["id"] != "active" || s["status"] != "waiting_input" {
		t.Fatal(s)
	}
	if s := sessionStatus(gin.H{"id": "done", "status": "completed"}, queue); s["id"] != "later" || s["status"] != "queued" {
		t.Fatal(s)
	}
	if s := sessionStatus(nil, nil); s["status"] != "idle" {
		t.Fatal(s)
	}
}
