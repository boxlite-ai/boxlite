// SPDX-License-Identifier: AGPL-3.0-only

package boxlogs

import (
	"bytes"
	"context"
	"encoding/json"
	"io"
	"net/http"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"go.opentelemetry.io/collector/client"
	"go.opentelemetry.io/collector/consumer"
	"go.opentelemetry.io/collector/consumer/consumererror"
	"go.opentelemetry.io/collector/pdata/pcommon"
	"go.opentelemetry.io/collector/pdata/plog"
	"go.opentelemetry.io/collector/processor"
)

type roundTripFunc func(*http.Request) (*http.Response, error)

func (f roundTripFunc) RoundTrip(r *http.Request) (*http.Response, error) { return f(r) }

func httpResp(code int, body string) *http.Response {
	return &http.Response{
		StatusCode: code,
		Header:     make(http.Header),
		Body:       io.NopCloser(strings.NewReader(body)),
	}
}

func makeMultiBoxLogs(entries ...struct {
	boxID  string
	source string
	stream string
	body   string
}) plog.Logs {
	ld := plog.NewLogs()
	ts := pcommon.NewTimestampFromTime(time.UnixMilli(1_700_000_000_000))
	for _, e := range entries {
		rl := ld.ResourceLogs().AppendEmpty()
		rl.Resource().Attributes().PutStr(attrBoxID, e.boxID)
		lr := rl.ScopeLogs().AppendEmpty().LogRecords().AppendEmpty()
		lr.SetTimestamp(ts)
		lr.Body().SetStr(e.body)
		lr.Attributes().PutStr(attrLogSource, e.source)
		lr.Attributes().PutStr(attrLogStream, e.stream)
		lr.Attributes().PutStr(attrLogExecutionID, "exec-1")
	}
	return ld
}

func runnerCtx(token string) context.Context {
	md := map[string][]string{HeaderMarker: {"v1"}}
	if token != "" {
		md["authorization"] = []string{"Bearer " + token}
	}
	return client.NewContext(context.Background(), client.Info{Metadata: client.NewMetadata(md)})
}

func TestPassthroughRegularOTLPLogs(t *testing.T) {
	var forwarded atomic.Int32
	next, _ := consumer.NewLogs(func(_ context.Context, _ plog.Logs) error {
		forwarded.Add(1)
		return nil
	})
	proc, err := create(context.Background(), processor.Settings{}, defaultConfig(), next)
	if err != nil {
		t.Fatal(err)
	}

	ld := plog.NewLogs()
	ld.ResourceLogs().AppendEmpty().ScopeLogs().AppendEmpty().LogRecords().AppendEmpty().Body().SetStr("regular")
	if err := proc.ConsumeLogs(context.Background(), ld); err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if forwarded.Load() != 1 {
		t.Fatalf("expected regular OTLP logs to pass through, got %d", forwarded.Load())
	}
}

func TestBoxLogsBulkOwnershipFilterAndClickHouseInsert(t *testing.T) {
	var mu sync.Mutex
	var inserted []clickHouseRow
	var lastQuery string

	httpClient := &http.Client{
		Transport: roundTripFunc(func(r *http.Request) (*http.Response, error) {
			switch r.URL.Host {
			case "api.test":
				if r.URL.Path != "/runners/me/box-log-owners" {
					return httpResp(http.StatusNotFound, "not found"), nil
				}
				if r.Header.Get("Authorization") != "Bearer runner-tok" || r.Header.Get("X-BoxLite-Source") != "runner" {
					return httpResp(http.StatusUnauthorized, "unauthorized"), nil
				}
				var buf bytes.Buffer
				_ = json.NewEncoder(&buf).Encode(map[string]boxOwner{
					"box-enabled": {OrganizationID: "org-1"},
				})
				return httpResp(http.StatusOK, buf.String()), nil
			case "clickhouse.test":
				mu.Lock()
				defer mu.Unlock()
				lastQuery = r.URL.RawQuery
				raw, _ := io.ReadAll(r.Body)
				for _, line := range strings.Split(strings.TrimSpace(string(raw)), "\n") {
					if line == "" {
						continue
					}
					var row clickHouseRow
					if err := json.Unmarshal([]byte(line), &row); err != nil {
						t.Errorf("bad JSONEachRow: %v", err)
					}
					inserted = append(inserted, row)
				}
				return httpResp(http.StatusOK, ""), nil
			default:
				return httpResp(http.StatusBadGateway, "unexpected host"), nil
			}
		}),
	}

	var forwarded atomic.Int32
	next, _ := consumer.NewLogs(func(_ context.Context, _ plog.Logs) error {
		forwarded.Add(1)
		return nil
	})
	cfg := defaultConfig().(*Config)
	cfg.APIURL = "http://api.test"
	cfg.Endpoint = "http://clickhouse.test"
	cfg.Username = "default"
	cfg.Password = "secret"

	proc, err := createWithClient(context.Background(), processor.Settings{}, cfg, next, httpClient)
	if err != nil {
		t.Fatal(err)
	}

	ld := makeMultiBoxLogs(
		struct {
			boxID  string
			source string
			stream string
			body   string
		}{"box-enabled", "main", "stdout", "hello"},
		struct {
			boxID  string
			source string
			stream string
			body   string
		}{"box-disabled", "main", "stdout", "dropped"},
	)

	if err := proc.ConsumeLogs(runnerCtx("runner-tok"), ld); err != nil {
		t.Fatalf("consume failed: %v", err)
	}
	if forwarded.Load() != 0 {
		t.Fatalf("expected runner runtime logs to terminate, not forward to next")
	}

	mu.Lock()
	defer mu.Unlock()
	if len(inserted) != 1 || inserted[0].OrganizationID != "org-1" || inserted[0].BoxID != "box-enabled" || inserted[0].Body != "hello" {
		t.Fatalf("unexpected inserted rows: %+v", inserted)
	}
	if !strings.Contains(lastQuery, "INSERT+INTO+otel.box_log") || !strings.Contains(lastQuery, "wait_for_async_insert=1") {
		t.Fatalf("unexpected ClickHouse query: %q", lastQuery)
	}
}

func TestBoxLogsAuthErrorsAndRetryability(t *testing.T) {
	for _, tc := range []struct {
		name      string
		status    int
		permanent bool
	}{
		{"unauthorized", http.StatusUnauthorized, true},
		{"rate_limited", http.StatusTooManyRequests, false},
		{"upstream_500", http.StatusInternalServerError, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			httpClient := &http.Client{
				Transport: roundTripFunc(func(_ *http.Request) (*http.Response, error) {
					return httpResp(tc.status, tc.name), nil
				}),
			}
			cfg := defaultConfig().(*Config)
			cfg.APIURL = "http://api.test"
			cfg.Endpoint = "http://clickhouse.test"
			next, _ := consumer.NewLogs(func(_ context.Context, _ plog.Logs) error { return nil })
			proc, _ := createWithClient(context.Background(), processor.Settings{}, cfg, next, httpClient)

			ld := makeMultiBoxLogs(struct {
				boxID  string
				source string
				stream string
				body   string
			}{"box-1", "main", "stdout", "x"})
			err := proc.ConsumeLogs(runnerCtx("tok"), ld)
			if err == nil {
				t.Fatalf("expected error")
			}
			if consumererror.IsPermanent(err) != tc.permanent {
				t.Fatalf("expected permanent=%v, got err=%v", tc.permanent, err)
			}
		})
	}
}
