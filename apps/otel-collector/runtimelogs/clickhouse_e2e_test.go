// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package runtimelogs

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"
)

// TestRealClickHouseEndToEnd verifies box-runtime-schema.sql, box-logs-accounts.sql,
// least-privilege writer/reader isolation, ZSTD async_insert confirmation,
// ReplacingMergeTree retry idempotency, and customer OTLP fault isolation
// against a real ClickHouse instance when CLICKHOUSE_TEST_URL is set.
func TestRealClickHouseEndToEnd(t *testing.T) {
	chURL := strings.TrimRight(os.Getenv("CLICKHOUSE_TEST_URL"), "/")
	if chURL == "" {
		t.Skip("set CLICKHOUSE_TEST_URL to run real ClickHouse E2E test")
	}
	adminUser := os.Getenv("CLICKHOUSE_ADMIN_USER")
	if adminUser == "" {
		adminUser = "default"
	}
	adminPass := os.Getenv("CLICKHOUSE_ADMIN_PASSWORD")

	execSQL := func(user, pass, sql string) (int, string) {
		req, err := http.NewRequest(http.MethodPost, chURL+"/", strings.NewReader(sql))
		if err != nil {
			t.Fatal(err)
		}
		if user != "" {
			req.Header.Set("X-ClickHouse-User", user)
			req.Header.Set("X-ClickHouse-Key", pass)
		}
		resp, err := http.DefaultClient.Do(req)
		if err != nil {
			t.Fatal(err)
		}
		defer resp.Body.Close()
		b, _ := io.ReadAll(resp.Body)
		return resp.StatusCode, string(b)
	}

	mustSQL := func(user, pass, sql string) string {
		t.Helper()
		for _, stmt := range splitSQLStatements(sql) {
			code, out := execSQL(user, pass, stmt)
			if code < 200 || code >= 300 {
				t.Fatalf("ClickHouse SQL failed (%d) for %q: %s", code, stmt, out)
			}
		}
		return ""
	}

	// 1. Apply real repo schema + accounts SQL.
	schemaPath := filepath.Join("..", "..", "infra", "clickhouse", "box-runtime-schema.sql")
	schemaSQL, err := os.ReadFile(schemaPath)
	if err != nil {
		t.Fatalf("read schema SQL: %v", err)
	}
	mustSQL(adminUser, adminPass, "DROP TABLE IF EXISTS box_runtime.box_logs")
	mustSQL(adminUser, adminPass, string(schemaSQL))

	accountsPath := filepath.Join("..", "..", "infra", "clickhouse", "box-logs-accounts.sql")
	accountsRaw, err := os.ReadFile(accountsPath)
	if err != nil {
		t.Fatalf("read accounts SQL: %v", err)
	}
	writerPass := "writer_e2e_pw"
	readerPass := "reader_e2e_pw"
	mustSQL(adminUser, adminPass, fmt.Sprintf(`CREATE USER IF NOT EXISTS "box_logs_writer" IDENTIFIED WITH plaintext_password BY '%s'`, writerPass))
	mustSQL(adminUser, adminPass, fmt.Sprintf(`CREATE USER IF NOT EXISTS "box_logs_reader" IDENTIFIED WITH plaintext_password BY '%s'`, readerPass))
	accountsSQL := strings.ReplaceAll(string(accountsRaw), "__BOX_LOGS_WRITER__", `"box_logs_writer"`)
	accountsSQL = strings.ReplaceAll(accountsSQL, "__BOX_LOGS_READER__", `"box_logs_reader"`)
	accountsSQL = strings.ReplaceAll(accountsSQL, "__BOX_LOGS_READER_PROFILE__", `"box_logs_reader_limits"`)
	mustSQL(adminUser, adminPass, accountsSQL)

	// Verify reader is read-only (INSERT must fail) and writer cannot SELECT.
	if code, _ := execSQL("box_logs_reader", readerPass, "INSERT INTO box_runtime.box_logs (organization_id) VALUES ('bad')"); code < 400 {
		t.Fatalf("box_logs_reader must not be allowed to INSERT, got HTTP %d", code)
	}
	if code, _ := execSQL("box_logs_writer", writerPass, "SELECT count() FROM box_runtime.box_logs"); code < 400 {
		t.Fatalf("box_logs_writer must not be allowed to SELECT, got HTTP %d", code)
	}

	// 2. Wire real ClickHouseWriter (as box_logs_writer) + failing CustomerOTLPForwarder.
	var customerAttempts atomic.Int32
	deadCustomer := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		customerAttempts.Add(1)
		w.WriteHeader(http.StatusBadGateway)
	}))
	defer deadCustomer.Close()

	writer, err := NewClickHouseWriter(ClickHouseWriterConfig{
		Endpoint:            chURL,
		Database:            "box_runtime",
		Table:               "box_logs",
		Username:            "box_logs_writer",
		Password:            writerPass,
		FlushInterval:       30 * time.Millisecond,
		IdempotencyCacheTTL: 1 * time.Millisecond, // force actual duplicate ClickHouse insert to verify ReplacingMergeTree!
	})
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	writer.Start(ctx)
	defer writer.Shutdown(context.Background())

	forwarder := NewCustomerOTLPForwarder(32, 2, &http.Client{Timeout: time.Second}, nil)
	forwarder.Start(ctx)
	defer forwarder.Shutdown()

	auth := stubAuth{
		fn: func(_ context.Context, token, boxID string, epoch uint32) (*AuthResult, error) {
			if token != "runner-e2e" {
				return nil, &AuthError{StatusCode: http.StatusUnauthorized, Message: "bad token"}
			}
			return &AuthResult{
				OrganizationID:  "org-e2e",
				BoxID:           boxID,
				RunnerID:        "runner-e2e",
				Epoch:           epoch,
				MainLogsEnabled: true,
				ExecLogsEnabled: true,
				OtelConfig:      &CustomerOtelConfig{Endpoint: deadCustomer.URL},
			}, nil
		},
	}

	ingestSrv := httptest.NewServer(NewIngestHandler(HandlerConfig{}, auth, writer, forwarder, nil))
	defer ingestSrv.Close()

	// 3. Send batch twice (simulating lost ACK retry across replicas) to test ReplacingMergeTree idempotency.
	payload := makeZstdOTLP(t, "box-e2e-1", 2, []map[string]any{
		makeRec(1, "main", "stdout", "first boot line", ""),
		makeRec(2, "main", "stdout", "", "rate_limited"),
		makeRec(3, "exec", "stderr", "exec stderr line", ""),
	})
	for attempt := 0; attempt < 2; attempt++ {
		req, _ := http.NewRequest(http.MethodPost, ingestSrv.URL+"/v1/logs", bytes.NewReader(payload))
		req.Header.Set("Authorization", "Bearer runner-e2e")
		req.Header.Set("Content-Encoding", "zstd")
		resp, err := http.DefaultClient.Do(req)
		if err != nil {
			t.Fatal(err)
		}
		resp.Body.Close()
		if resp.StatusCode != http.StatusOK {
			t.Fatalf("attempt %d expected 200, got %d", attempt+1, resp.StatusCode)
		}
		time.Sleep(5 * time.Millisecond)
	}

	// 4. Query as box_logs_reader using FINAL / LIMIT 1 BY (epoch, seq) — must see exact 3 deduplicated rows in order.
	query := url.QueryEscape(`SELECT organization_id, box_id, epoch, seq, source, stream, execution_id, gap_reason, dropped_records, dropped_bytes, body FROM box_runtime.box_logs FINAL WHERE organization_id = 'org-e2e' AND box_id = 'box-e2e-1' ORDER BY epoch, seq FORMAT JSONEachRow`)
	req, _ := http.NewRequest(http.MethodGet, chURL+"/?query="+query, nil)
	req.Header.Set("X-ClickHouse-User", "box_logs_reader")
	req.Header.Set("X-ClickHouse-Key", readerPass)
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	raw, _ := io.ReadAll(resp.Body)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("box_logs_reader SELECT failed (%d): %s", resp.StatusCode, string(raw))
	}

	lines := strings.Split(strings.TrimSpace(string(raw)), "\n")
	if len(lines) != 3 {
		t.Fatalf("expected 3 deduplicated rows via FINAL, got %d:\n%s", len(lines), string(raw))
	}
	var rows []map[string]any
	for _, line := range lines {
		var m map[string]any
		if err := json.Unmarshal([]byte(line), &m); err != nil {
			t.Fatal(err)
		}
		rows = append(rows, m)
	}
	if rows[0]["seq"] != "1" || rows[0]["body"] != "first boot line" || rows[0]["source"] != "main" {
		t.Fatalf("unexpected row 0: %v", rows[0])
	}
	if rows[1]["seq"] != "2" || rows[1]["gap_reason"] != "rate_limited" || rows[1]["dropped_records"] != "12" || rows[1]["dropped_bytes"] != nil {
		t.Fatalf("unexpected gap row 1: %v", rows[1])
	}
	if rows[2]["seq"] != "3" || rows[2]["source"] != "exec" || rows[2]["stream"] != "stderr" || rows[2]["body"] != "exec stderr line" {
		t.Fatalf("unexpected row 2: %v", rows[2])
	}
}

func splitSQLStatements(sql string) []string {
	var stmts []string
	var cur strings.Builder
	for _, line := range strings.Split(sql, "\n") {
		trimmed := strings.TrimSpace(line)
		if trimmed == "" || strings.HasPrefix(trimmed, "--") {
			continue
		}
		cur.WriteString(line)
		cur.WriteByte('\n')
		if strings.HasSuffix(trimmed, ";") {
			stmts = append(stmts, strings.TrimSpace(strings.TrimSuffix(strings.TrimSpace(cur.String()), ";")))
			cur.Reset()
		}
	}
	if rest := strings.TrimSpace(cur.String()); rest != "" {
		stmts = append(stmts, rest)
	}
	return stmts
}
