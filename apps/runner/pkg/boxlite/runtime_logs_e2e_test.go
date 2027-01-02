//go:build boxlite_runner && boxlite_integration

package boxlite

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/klauspost/compress/zstd"
	"go.opentelemetry.io/collector/client"
	"go.opentelemetry.io/collector/consumer"
	"go.opentelemetry.io/collector/consumer/consumererror"
	"go.opentelemetry.io/collector/pdata/plog"
	"go.opentelemetry.io/collector/processor"

	"github.com/boxlite-ai/otel-collector/exporter/boxlogs"
	"github.com/boxlite-ai/runner/cmd/runner/config"
	"github.com/boxlite-ai/runner/internal/runtimelogs"
	"github.com/boxlite-ai/runner/pkg/api/dto"
)

type e2eOwners struct {
	mu     sync.RWMutex
	owners map[string]string
}

func (a *e2eOwners) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	if r.Header.Get("Authorization") != "Bearer runner-e2e-token" {
		http.Error(w, "unauthorized", http.StatusUnauthorized)
		return
	}
	var ids []string
	if err := json.NewDecoder(r.Body).Decode(&ids); err != nil {
		http.Error(w, "bad request", http.StatusBadRequest)
		return
	}
	a.mu.RLock()
	out := make(map[string]map[string]string, len(ids))
	for _, id := range ids {
		if org, ok := a.owners[id]; ok {
			out[id] = map[string]string{"organizationId": org}
		}
	}
	a.mu.RUnlock()
	_ = json.NewEncoder(w).Encode(out)
}

func newE2EBoxLogsHandler(t testing.TB, apiURL, chURL, user, pass string) http.Handler {
	t.Helper()
	factory := boxlogs.NewFactory()
	cfg := factory.CreateDefaultConfig().(*boxlogs.Config)
	cfg.APIURL = apiURL
	cfg.Endpoint = chURL
	cfg.Username = user
	cfg.Password = pass
	next, err := consumer.NewLogs(func(_ context.Context, _ plog.Logs) error { return nil })
	if err != nil {
		t.Fatal(err)
	}
	proc, err := factory.CreateLogs(context.Background(), processor.Settings{}, cfg, next)
	if err != nil {
		t.Fatal(err)
	}
	var unmarshaler plog.JSONUnmarshaler
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var bodyReader io.Reader = r.Body
		if r.Header.Get("Content-Encoding") == "zstd" {
			dec, err := zstd.NewReader(r.Body)
			if err != nil {
				http.Error(w, err.Error(), http.StatusBadRequest)
				return
			}
			defer dec.Close()
			bodyReader = dec
		}
		raw, err := io.ReadAll(bodyReader)
		if err != nil {
			http.Error(w, err.Error(), http.StatusBadRequest)
			return
		}
		ld, err := unmarshaler.UnmarshalLogs(raw)
		if err != nil {
			http.Error(w, err.Error(), http.StatusBadRequest)
			return
		}
		md := map[string][]string{}
		for k, vals := range r.Header {
			md[strings.ToLower(k)] = vals
		}
		ctx := client.NewContext(r.Context(), client.Info{Metadata: client.NewMetadata(md)})
		if err := proc.ConsumeLogs(ctx, ld); err != nil {
			if consumererror.IsPermanent(err) {
				http.Error(w, err.Error(), http.StatusBadRequest)
			} else {
				http.Error(w, err.Error(), http.StatusServiceUnavailable)
			}
			return
		}
		w.WriteHeader(http.StatusOK)
	})
}

func queryClickHouseRows(ctx context.Context, t testing.TB, chURL, user, pass, orgID, boxID string) []map[string]any {
	t.Helper()
	queryCtx, cancel := context.WithTimeout(ctx, 10*time.Second)
	defer cancel()
	q := url.QueryEscape(fmt.Sprintf(
		`SELECT source, stream, execution_id, body FROM otel.box_log WHERE organization_id = '%s' AND box_id = '%s' ORDER BY timestamp FORMAT JSONEachRow`,
		orgID, boxID,
	))
	req, err := http.NewRequestWithContext(queryCtx, http.MethodGet, chURL+"/?query="+q, nil)
	if err != nil {
		t.Fatal(err)
	}
	req.Header.Set("X-ClickHouse-User", user)
	req.Header.Set("X-ClickHouse-Key", pass)
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	raw, err := io.ReadAll(resp.Body)
	if err != nil {
		t.Fatal(err)
	}
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("ClickHouse query failed (%d): %s", resp.StatusCode, string(raw))
	}
	var out []map[string]any
	for _, line := range strings.Split(strings.TrimSpace(string(raw)), "\n") {
		if line == "" {
			continue
		}
		var row map[string]any
		if err := json.Unmarshal([]byte(line), &row); err != nil {
			t.Fatal(err)
		}
		out = append(out, row)
	}
	return out
}

// TestRuntimeLogsEndToEndRealBoxToClickHouse boots a real local BoxLite VM through
// Runner private CGO bridge -> Manager -> boxlogs processor -> ClickHouse otel.box_log.
func TestRuntimeLogsEndToEndRealBoxToClickHouse(t *testing.T) {
	chURL := strings.TrimRight(os.Getenv("CLICKHOUSE_TEST_URL"), "/")
	if chURL == "" {
		t.Skip("set CLICKHOUSE_TEST_URL to run real Box -> Runner -> Collector -> ClickHouse E2E")
	}
	chUser := os.Getenv("CLICKHOUSE_TEST_USER")
	if chUser == "" {
		chUser = "default"
	}
	chPass := os.Getenv("CLICKHOUSE_TEST_PASSWORD")

	t.Setenv("BOXLITE_API_URL", "http://127.0.0.1")
	t.Setenv("BOXLITE_RUNNER_TOKEN", "runner-e2e-token")
	t.Setenv("ENVIRONMENT", "development")
	_, _ = config.GetConfig()

	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Minute)
	defer cancel()

	owners := &e2eOwners{owners: make(map[string]string)}
	apiSrv := httptest.NewServer(owners)
	defer apiSrv.Close()
	ingestSrv := httptest.NewServer(newE2EBoxLogsHandler(t, apiSrv.URL, chURL, chUser, chPass))
	defer ingestSrv.Close()

	mgr := runtimelogs.NewManager(ctx, runtimelogs.ManagerConfig{
		CollectorEndpoint: ingestSrv.URL,
		RunnerToken:       "runner-e2e-token",
		FlushInterval:     100 * time.Millisecond,
		RateLimit: runtimelogs.RateLimitConfig{
			BytesPerSec:  128 * 1024,
			BytesBurst:   512 * 1024,
			MaxLineBytes: 32 * 1024,
			BatchFlushMS: 100,
		},
	})

	blClient, err := NewClient(ctx, ClientConfig{
		HomeDir:     t.TempDir(),
		RuntimeLogs: mgr,
	})
	if err != nil {
		mgr.Shutdown(5 * time.Second)
		t.Fatalf("NewClient failed: %v", err)
	}
	defer blClient.Close()
	defer mgr.Shutdown(5 * time.Second)

	orgID := fmt.Sprintf("org-e2e-%d", time.Now().UnixNano())
	boxID := "e2e-runtime-logs"
	owners.mu.Lock()
	owners.owners[boxID] = orgID
	owners.mu.Unlock()

	outboundFalse := false
	image := os.Getenv("BOXLITE_E2E_IMAGE")
	if image == "" {
		image = "alpine:latest"
	}
	if _, _, err := blClient.Create(ctx, dto.CreateBoxDTO{
		Id:                 boxID,
		Image:              image,
		OrganizationId:     &orgID,
		OutboundEnabled:    &outboundFalse,
		Entrypoint:         []string{"sh", "-c", "echo main-hello; sleep 2"},
		RuntimeLogsEnabled: true,
	}); err != nil {
		t.Fatalf("Create failed: %v", err)
	}
	defer func() { _ = blClient.Destroy(ctx, boxID) }()

	deadline := time.Now().Add(15 * time.Second)
	for time.Now().Before(deadline) {
		rows := queryClickHouseRows(ctx, t, chURL, chUser, chPass, orgID, boxID)
		for _, r := range rows {
			if r["body"] == "main-hello" && r["source"] == "main" {
				return
			}
		}
		time.Sleep(250 * time.Millisecond)
	}
	t.Fatalf("timed out waiting for main-hello in otel.box_log")
}
