//go:build boxlite_runner && boxlite_integration

package boxlite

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
	"runtime"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	collectorlogs "github.com/boxlite-ai/otel-collector/runtimelogs"
	"github.com/boxlite-ai/runner/cmd/runner/config"
	"github.com/boxlite-ai/runner/internal/runtimelogs"
	"github.com/boxlite-ai/runner/pkg/api/dto"
)

type e2eAuth struct {
	mu       sync.RWMutex
	policies map[string]collectorlogs.AuthResult
}

func (a *e2eAuth) Authorize(_ context.Context, token, boxID string, epoch uint32) (*collectorlogs.AuthResult, error) {
	if token != "runner-e2e-token" {
		return nil, &collectorlogs.AuthError{StatusCode: http.StatusUnauthorized, Message: "bad token"}
	}
	a.mu.RLock()
	defer a.mu.RUnlock()
	res, ok := a.policies[boxID]
	if !ok {
		return nil, &collectorlogs.AuthError{StatusCode: http.StatusForbidden, Message: "unknown box"}
	}
	if epoch != res.Epoch {
		return nil, &collectorlogs.AuthError{StatusCode: http.StatusConflict, Message: "stale epoch"}
	}
	cp := res
	return &cp, nil
}

func queryClickHouseRows(t testing.TB, chURL, readerPass, orgID, boxID string) []map[string]any {
	t.Helper()
	q := url.QueryEscape(fmt.Sprintf(
		`SELECT epoch, seq, source, stream, execution_id, gap_reason, dropped_records, dropped_bytes, is_truncated, body FROM box_runtime.box_logs FINAL WHERE organization_id = '%s' AND box_id = '%s' ORDER BY epoch, seq FORMAT JSONEachRow`,
		orgID, boxID,
	))
	req, _ := http.NewRequest(http.MethodGet, chURL+"/?query="+q, nil)
	req.Header.Set("X-ClickHouse-User", "box_logs_reader")
	req.Header.Set("X-ClickHouse-Key", readerPass)
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	raw, _ := io.ReadAll(resp.Body)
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

func e2eImage() string {
	if img := os.Getenv("BOXLITE_E2E_IMAGE"); img != "" {
		return img
	}
	return "alpine:latest"
}

// TestRuntimeLogsEndToEndRealBoxToClickHouse boots real local BoxLite VMs through
// the Runner private Rust-Go bridge -> FairQueue -> OTLP Uploader -> Collector ->
// real ClickHouse `box_runtime.box_logs`, verifying all 4 (main, exec) source
// combinations, short-lived SIGTERM tail capture, concurrent exec, restart epoch
// progression, and flood rate-limit gap insertion.
func TestRuntimeLogsEndToEndRealBoxToClickHouse(t *testing.T) {
	chURL := strings.TrimRight(os.Getenv("CLICKHOUSE_TEST_URL"), "/")
	if chURL == "" {
		t.Skip("set CLICKHOUSE_TEST_URL to run real Box -> Runner -> Collector -> ClickHouse E2E")
	}
	writerPass := os.Getenv("CLICKHOUSE_WRITER_PASSWORD")
	if writerPass == "" {
		writerPass = "writer_e2e_pw"
	}
	readerPass := os.Getenv("CLICKHOUSE_READER_PASSWORD")
	if readerPass == "" {
		readerPass = "reader_e2e_pw"
	}

	t.Setenv("BOXLITE_API_URL", "http://127.0.0.1")
	t.Setenv("BOXLITE_RUNNER_TOKEN", "runner-e2e-token")
	t.Setenv("ENVIRONMENT", "development")
	_, _ = config.GetConfig()

	ctx, cancel := context.WithTimeout(context.Background(), 4*time.Minute)
	defer cancel()

	chWriter, err := collectorlogs.NewClickHouseWriter(collectorlogs.ClickHouseWriterConfig{
		Endpoint:      chURL,
		Database:      "box_runtime",
		Table:         "box_logs",
		Username:      "box_logs_writer",
		Password:      writerPass,
		FlushInterval: 50 * time.Millisecond,
	})
	if err != nil {
		t.Fatal(err)
	}
	chWriter.Start(ctx)
	defer chWriter.Shutdown(context.Background())

	auth := &e2eAuth{policies: make(map[string]collectorlogs.AuthResult)}
	ingestSrv := httptest.NewServer(collectorlogs.NewIngestHandler(collectorlogs.HandlerConfig{}, auth, chWriter, nil, nil))
	defer ingestSrv.Close()

	mgr := runtimelogs.NewManager(ctx, runtimelogs.ManagerConfig{
		CollectorEndpoint: ingestSrv.URL,
		RunnerToken:       "runner-e2e-token",
		RateLimit: boxlite.RunnerRuntimeLogConfig{
			RecordsPerSec:  100,
			RecordsBurst:   500,
			BytesPerSec:    128 * 1024,
			BytesBurst:     512 * 1024,
			MaxLineBytes:   32 * 1024,
			PartialFlushMS: 500,
			BatchFlushMS:   100,
		},
	})
	defer mgr.Shutdown(5 * time.Second)

	homeDir := t.TempDir()
	client, err := NewClient(ctx, ClientConfig{
		HomeDir:     homeDir,
		RuntimeLogs: mgr,
	})
	if err != nil {
		t.Fatalf("NewClient failed: %v", err)
	}
	defer client.Close()

	image := e2eImage()
	// Pre-pull the test image with retry so transient Docker Hub token blips don't fail the first subtest.
	imgs, err := client.runtime.Images()
	if err != nil {
		t.Fatalf("runtime.Images failed: %v", err)
	}
	for attempt := 0; attempt < 3; attempt++ {
		if _, err = imgs.Pull(ctx, image); err == nil {
			break
		}
		time.Sleep(time.Second)
	}
	if err != nil {
		t.Fatalf("pre-pull %s failed: %v", image, err)
	}

	outboundFalse := false
	orgID := fmt.Sprintf("org-e2e-%d", time.Now().UnixNano())

	// 1. All 4 (main, exec) authorization combinations.
	cases := []struct {
		name        string
		boxID       string
		mainEnabled bool
		execEnabled bool
		wantMain    bool
		wantExec    bool
	}{
		{"all_off", "e2e-off", false, false, false, false},
		{"main_only", "e2e-main", true, false, true, false},
		{"exec_only", "e2e-exec", false, true, false, true},
		{"all_on", "e2e-both", true, true, true, true},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if tc.mainEnabled || tc.execEnabled {
				auth.mu.Lock()
				auth.policies[tc.boxID] = collectorlogs.AuthResult{
					OrganizationID:  orgID,
					BoxID:           tc.boxID,
					RunnerID:        "runner-e2e",
					Epoch:           1,
					MainLogsEnabled: tc.mainEnabled,
					ExecLogsEnabled: tc.execEnabled,
				}
				auth.mu.Unlock()
			}

			var policy *dto.RuntimeLogsPolicyDTO
			if tc.mainEnabled || tc.execEnabled {
				policy = &dto.RuntimeLogsPolicyDTO{
					MainEnabled: tc.mainEnabled,
					ExecEnabled: tc.execEnabled,
					Epoch:       1,
				}
			}
			_, _, err := client.Create(ctx, dto.CreateBoxDTO{
				Id:              tc.boxID,
				Image:           image,
				OsUser:          "root",
				MemoryQuota:     0.25,
				StorageQuota:    1,
				OutboundEnabled: &outboundFalse,
				OrganizationId:  &orgID,
				Cmd:             []string{"sh", "-c", "echo MAIN_FIRST_LINE; sleep 30"},
				RuntimeLogs:     policy,
			})
			if err != nil {
				t.Fatalf("Create %s failed: %v", tc.boxID, err)
			}
			defer func() { _ = client.Destroy(ctx, tc.boxID) }()

			res, err := client.Exec(ctx, tc.boxID, "sh", "-c", "echo EXEC_CMD_LINE && echo EXEC_ERR_LINE >&2")
			if err != nil || res.ExitCode != 0 {
				t.Fatalf("Exec %s failed: err=%v res=%+v", tc.boxID, err, res)
			}

			if err := client.Stop(ctx, tc.boxID, false); err != nil {
				t.Fatalf("Stop %s failed: %v", tc.boxID, err)
			}

			deadline := time.Now().Add(8 * time.Second)
			var rows []map[string]any
			for time.Now().Before(deadline) {
				rows = queryClickHouseRows(t, chURL, readerPass, orgID, tc.boxID)
				sawMain, sawExec, sawExecErr := false, false, false
				for _, r := range rows {
					if r["body"] == "MAIN_FIRST_LINE" && r["source"] == "main" {
						sawMain = true
					}
					if r["body"] == "EXEC_CMD_LINE" && r["source"] == "exec" {
						sawExec = true
					}
					if r["body"] == "EXEC_ERR_LINE" && r["source"] == "exec" && r["stream"] == "stderr" {
						sawExecErr = true
					}
				}
				if sawMain == tc.wantMain && sawExec == tc.wantExec && sawExecErr == tc.wantExec {
					if !tc.wantMain && !tc.wantExec {
						time.Sleep(500 * time.Millisecond)
						rows = queryClickHouseRows(t, chURL, readerPass, orgID, tc.boxID)
					}
					break
				}
				time.Sleep(200 * time.Millisecond)
			}

			sawMain, sawExec, sawExecErr := false, false, false
			for _, r := range rows {
				if r["body"] == "MAIN_FIRST_LINE" && r["source"] == "main" {
					sawMain = true
				}
				if r["body"] == "EXEC_CMD_LINE" && r["source"] == "exec" {
					sawExec = true
				}
				if r["body"] == "EXEC_ERR_LINE" && r["source"] == "exec" && r["stream"] == "stderr" {
					sawExecErr = true
				}
			}
			if sawMain != tc.wantMain || sawExec != tc.wantExec || sawExecErr != tc.wantExec {
				t.Fatalf("%s mismatch: wantMain=%v(got %v) wantExec=%v(got %v, stderr %v); rows=%+v",
					tc.name, tc.wantMain, sawMain, tc.wantExec, sawExec, sawExecErr, rows)
			}
		})
	}

	// 2. Short-lived SIGTERM tail + concurrent StartExecution + restart epoch 1 -> epoch 2.
	t.Run("sigterm_concurrent_exec_and_restart_epoch", func(t *testing.T) {
		boxID := "e2e-lifecycle"
		auth.mu.Lock()
		auth.policies[boxID] = collectorlogs.AuthResult{
			OrganizationID:  orgID,
			BoxID:           boxID,
			RunnerID:        "runner-e2e",
			Epoch:           1,
			MainLogsEnabled: true,
			ExecLogsEnabled: true,
		}
		auth.mu.Unlock()

		_, _, err := client.Create(ctx, dto.CreateBoxDTO{
			Id:              boxID,
			Image:           image,
			OsUser:          "root",
			MemoryQuota:     0.25,
			StorageQuota:    1,
			OutboundEnabled: &outboundFalse,
			OrganizationId:  &orgID,
			Cmd:             []string{"sh", "-c", "trap 'echo SIGTERM_TAIL_LINE; exit 0' TERM; echo BOOT_FIRST_LINE; while true; do sleep 1; done"},
			RuntimeLogs:     &dto.RuntimeLogsPolicyDTO{MainEnabled: true, ExecEnabled: true, Epoch: 1},
		})
		if err != nil {
			t.Fatalf("Create %s failed: %v", boxID, err)
		}
		defer func() { _ = client.Destroy(ctx, boxID) }()

		// Concurrent streaming execution alongside runtime logs subscription.
		var liveOut bytes.Buffer
		execHandle, err := client.StartExecution(ctx, boxID, "sh", []string{"-c", "echo CONCURRENT_STREAM_OUT"}, &liveOut, io.Discard, false)
		if err != nil {
			t.Fatalf("StartExecution failed: %v", err)
		}
		waitCode, err := execHandle.Wait(ctx)
		if err != nil || waitCode != 0 {
			t.Fatalf("Wait failed: err=%v exitCode=%d", err, waitCode)
		}
		if !strings.Contains(liveOut.String(), "CONCURRENT_STREAM_OUT") {
			t.Fatalf("concurrent stdout broken: %q", liveOut.String())
		}

		// Graceful stop -> triggers SIGTERM handler before VM exit.
		if err := client.Stop(ctx, boxID, false); err != nil {
			t.Fatalf("Stop epoch 1 failed: %v", err)
		}

		// Restart with epoch 2.
		auth.mu.Lock()
		auth.policies[boxID] = collectorlogs.AuthResult{
			OrganizationID:  orgID,
			BoxID:           boxID,
			RunnerID:        "runner-e2e",
			Epoch:           2,
			MainLogsEnabled: true,
			ExecLogsEnabled: true,
		}
		auth.mu.Unlock()

		if _, err := client.StartWithRuntimeLogs(ctx, boxID, nil, nil, &dto.RuntimeLogsPolicyDTO{
			MainEnabled: true,
			ExecEnabled: true,
			Epoch:       2,
		}); err != nil {
			t.Fatalf("StartWithRuntimeLogs epoch 2 failed: %v", err)
		}
		if res, err := client.Exec(ctx, boxID, "sh", "-c", "echo EPOCH2_EXEC_LINE"); err != nil || res.ExitCode != 0 {
			t.Fatalf("Exec epoch 2 failed: err=%v res=%+v", err, res)
		}
		if err := client.Stop(ctx, boxID, false); err != nil {
			t.Fatalf("Stop epoch 2 failed: %v", err)
		}

		deadline := time.Now().Add(10 * time.Second)
		var rows []map[string]any
		var sawBoot1, sawTerm1, sawExec1, sawBoot2, sawExec2 bool
		for time.Now().Before(deadline) {
			rows = queryClickHouseRows(t, chURL, readerPass, orgID, boxID)
			sawBoot1, sawTerm1, sawExec1, sawBoot2, sawExec2 = false, false, false, false, false
			for _, r := range rows {
				ep := int(r["epoch"].(float64))
				body, _ := r["body"].(string)
				if ep == 1 && body == "BOOT_FIRST_LINE" {
					sawBoot1 = true
				}
				if ep == 1 && body == "SIGTERM_TAIL_LINE" {
					sawTerm1 = true
				}
				if ep == 1 && body == "CONCURRENT_STREAM_OUT" {
					sawExec1 = true
				}
				if ep == 2 && body == "BOOT_FIRST_LINE" {
					sawBoot2 = true
				}
				if ep == 2 && body == "EPOCH2_EXEC_LINE" {
					sawExec2 = true
				}
			}
			if sawBoot1 && sawTerm1 && sawExec1 && sawBoot2 && sawExec2 {
				break
			}
			time.Sleep(200 * time.Millisecond)
		}
		if !sawBoot1 || !sawTerm1 || !sawExec1 || !sawBoot2 || !sawExec2 {
			t.Fatalf("lifecycle mismatch boot1=%v term1=%v exec1=%v boot2=%v exec2=%v rows=%+v",
				sawBoot1, sawTerm1, sawExec1, sawBoot2, sawExec2, rows)
		}
	})

	// 3. Real VM `yes` flood -> triggers rate_limit gap while keeping Exec responsive.
	t.Run("yes_flood_rate_limit_gap", func(t *testing.T) {
		boxID := "e2e-flood"
		auth.mu.Lock()
		auth.policies[boxID] = collectorlogs.AuthResult{
			OrganizationID:  orgID,
			BoxID:           boxID,
			RunnerID:        "runner-e2e",
			Epoch:           1,
			MainLogsEnabled: true,
			ExecLogsEnabled: true,
		}
		auth.mu.Unlock()

		_, _, err := client.Create(ctx, dto.CreateBoxDTO{
			Id:              boxID,
			Image:           image,
			OsUser:          "root",
			MemoryQuota:     0.25,
			StorageQuota:    1,
			OutboundEnabled: &outboundFalse,
			OrganizationId:  &orgID,
			Cmd:             []string{"sh", "-c", "sleep 30"},
			RuntimeLogs:     &dto.RuntimeLogsPolicyDTO{MainEnabled: true, ExecEnabled: true, Epoch: 1},
		})
		if err != nil {
			t.Fatalf("Create %s failed: %v", boxID, err)
		}
		defer func() { _ = client.Destroy(ctx, boxID) }()

		// Generate ~2 MiB of rapid lines (well above 512 KiB burst & 500 record burst).
		res, err := client.Exec(ctx, boxID, "sh", "-c", "yes 0123456789abcdef0123456789abcdef | head -n 40000; echo AFTER_FLOOD_OK")
		if err != nil || res.ExitCode != 0 {
			t.Fatalf("flood exec failed: err=%v res=%+v", err, res)
		}
		// Box remains responsive to subsequent exec.
		probe, err := client.Exec(ctx, boxID, "sh", "-c", "echo HEALTHY_PROBE")
		if err != nil || probe.ExitCode != 0 {
			t.Fatalf("post-flood probe failed: err=%v res=%+v", err, probe)
		}
		if err := client.Stop(ctx, boxID, false); err != nil {
			t.Fatalf("Stop %s failed: %v", boxID, err)
		}

		deadline := time.Now().Add(10 * time.Second)
		sawGap := false
		var rows []map[string]any
		for time.Now().Before(deadline) {
			rows = queryClickHouseRows(t, chURL, readerPass, orgID, boxID)
			for _, r := range rows {
				if gr, _ := r["gap_reason"].(string); gr != "" {
					sawGap = true
				}
			}
			if sawGap {
				break
			}
			time.Sleep(200 * time.Millisecond)
		}
		if !sawGap {
			t.Fatalf("expected rate_limit/overflow gap row after flood; got %d rows", len(rows))
		}
	})
}

// TestRuntimeLogsLocalBenchmarks executes local macOS libkrun + Docker ClickHouse
// benchmarks when RUN_RUNTIME_LOGS_BENCH=1 and CLICKHOUSE_TEST_URL are set.
func TestRuntimeLogsLocalBenchmarks(t *testing.T) {
	if os.Getenv("RUN_RUNTIME_LOGS_BENCH") != "1" {
		t.Skip("set RUN_RUNTIME_LOGS_BENCH=1 and CLICKHOUSE_TEST_URL to run local benchmarks")
	}
	chURL := strings.TrimRight(os.Getenv("CLICKHOUSE_TEST_URL"), "/")
	if chURL == "" {
		t.Skip("set CLICKHOUSE_TEST_URL to run local benchmarks")
	}
	writerPass := os.Getenv("CLICKHOUSE_WRITER_PASSWORD")
	if writerPass == "" {
		writerPass = "writer_e2e_pw"
	}
	readerPass := os.Getenv("CLICKHOUSE_READER_PASSWORD")
	if readerPass == "" {
		readerPass = "reader_e2e_pw"
	}

	t.Setenv("BOXLITE_API_URL", "http://127.0.0.1")
	t.Setenv("BOXLITE_RUNNER_TOKEN", "runner-e2e-token")
	t.Setenv("ENVIRONMENT", "development")
	_, _ = config.GetConfig()

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Minute)
	defer cancel()

	chWriter, err := collectorlogs.NewClickHouseWriter(collectorlogs.ClickHouseWriterConfig{
		Endpoint:      chURL,
		Database:      "box_runtime",
		Table:         "box_logs",
		Username:      "box_logs_writer",
		Password:      writerPass,
		FlushInterval: 50 * time.Millisecond,
	})
	if err != nil {
		t.Fatal(err)
	}
	chWriter.Start(ctx)
	defer chWriter.Shutdown(context.Background())

	var blockCollector atomic.Bool
	auth := &e2eAuth{policies: make(map[string]collectorlogs.AuthResult)}
	baseHandler := collectorlogs.NewIngestHandler(collectorlogs.HandlerConfig{}, auth, chWriter, nil, nil)
	ingestSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if blockCollector.Load() {
			w.WriteHeader(http.StatusServiceUnavailable)
			return
		}
		baseHandler.ServeHTTP(w, r)
	}))
	defer ingestSrv.Close()

	mgr := runtimelogs.NewManager(ctx, runtimelogs.ManagerConfig{
		CollectorEndpoint: ingestSrv.URL,
		RunnerToken:       "runner-e2e-token",
		RateLimit: boxlite.RunnerRuntimeLogConfig{
			RecordsPerSec:  100,
			RecordsBurst:   500,
			BytesPerSec:    128 * 1024,
			BytesBurst:     512 * 1024,
			MaxLineBytes:   32 * 1024,
			PartialFlushMS: 1000,
			BatchFlushMS:   100,
		},
	})
	defer mgr.Shutdown(5 * time.Second)

	client, err := NewClient(ctx, ClientConfig{
		HomeDir:     t.TempDir(),
		RuntimeLogs: mgr,
	})
	if err != nil {
		t.Fatalf("NewClient failed: %v", err)
	}
	defer client.Close()

	outboundFalse := false
	orgID := fmt.Sprintf("org-bench-%d", time.Now().UnixNano())
	image := e2eImage()
	imgs, err := client.runtime.Images()
	if err != nil {
		t.Fatalf("runtime.Images failed: %v", err)
	}
	for attempt := 0; attempt < 3; attempt++ {
		if _, err = imgs.Pull(ctx, image); err == nil {
			break
		}
		time.Sleep(time.Second)
	}
	if err != nil {
		t.Fatalf("pre-pull %s failed: %v", image, err)
	}

	measureExecLatencies := func(boxID string, n int) (p50, p99 time.Duration) {
		durs := make([]time.Duration, 0, n)
		for i := 0; i < n; i++ {
			start := time.Now()
			res, err := client.Exec(ctx, boxID, "sh", "-c", fmt.Sprintf("echo bench_exec_%d", i))
			if err != nil || res.ExitCode != 0 {
				t.Fatalf("bench exec failed on %s: err=%v res=%+v", boxID, err, res)
			}
			durs = append(durs, time.Since(start))
		}
		sort.Slice(durs, func(i, j int) bool { return durs[i] < durs[j] })
		return durs[len(durs)/2], durs[(len(durs)*99)/100]
	}

	var mem runtime.MemStats

	// Scenario 1: Baseline (logs disabled)
	t.Run("1_baseline_off", func(t *testing.T) {
		boxID := "bench-off"
		_, _, err := client.Create(ctx, dto.CreateBoxDTO{
			Id: boxID, Image: image, OsUser: "root", MemoryQuota: 0.25, StorageQuota: 1,
			OutboundEnabled: &outboundFalse, OrganizationId: &orgID, Cmd: []string{"sh", "-c", "sleep 60"},
		})
		if err != nil {
			t.Fatal(err)
		}
		defer func() { _ = client.Destroy(ctx, boxID) }()
		p50, p99 := measureExecLatencies(boxID, 20)
		runtime.ReadMemStats(&mem)
		t.Logf("BENCH baseline_off: exec_p50=%v exec_p99=%v heap_alloc_mb=%.2f", p50, p99, float64(mem.HeapAlloc)/1024/1024)
	})

	register := func(boxID string) {
		auth.mu.Lock()
		auth.policies[boxID] = collectorlogs.AuthResult{
			OrganizationID: orgID, BoxID: boxID, RunnerID: "runner-e2e", Epoch: 1,
			MainLogsEnabled: true, ExecLogsEnabled: true,
		}
		auth.mu.Unlock()
	}

	// Scenario 2: Normal logs (20 short execs)
	t.Run("2_normal_logs_and_short_execs", func(t *testing.T) {
		boxID := "bench-normal"
		register(boxID)
		_, _, err := client.Create(ctx, dto.CreateBoxDTO{
			Id: boxID, Image: image, OsUser: "root", MemoryQuota: 0.25, StorageQuota: 1,
			OutboundEnabled: &outboundFalse, OrganizationId: &orgID, Cmd: []string{"sh", "-c", "echo NORMAL_START; sleep 60"},
			RuntimeLogs: &dto.RuntimeLogsPolicyDTO{MainEnabled: true, ExecEnabled: true, Epoch: 1},
		})
		if err != nil {
			t.Fatal(err)
		}
		defer func() { _ = client.Destroy(ctx, boxID) }()
		start := time.Now()
		p50, p99 := measureExecLatencies(boxID, 20)
		_ = client.Stop(ctx, boxID, false)
		time.Sleep(1 * time.Second)
		rows := queryClickHouseRows(t, chURL, readerPass, orgID, boxID)
		runtime.ReadMemStats(&mem)
		t.Logf("BENCH normal_20_execs: total=%v exec_p50=%v exec_p99=%v ch_rows=%d heap_alloc_mb=%.2f",
			time.Since(start), p50, p99, len(rows), float64(mem.HeapAlloc)/1024/1024)
	})

	// Scenario 3: `yes` flood
	t.Run("3_yes_flood", func(t *testing.T) {
		boxID := "bench-flood"
		register(boxID)
		_, _, err := client.Create(ctx, dto.CreateBoxDTO{
			Id: boxID, Image: image, OsUser: "root", MemoryQuota: 0.25, StorageQuota: 1,
			OutboundEnabled: &outboundFalse, OrganizationId: &orgID, Cmd: []string{"sh", "-c", "sleep 60"},
			RuntimeLogs: &dto.RuntimeLogsPolicyDTO{MainEnabled: true, ExecEnabled: true, Epoch: 1},
		})
		if err != nil {
			t.Fatal(err)
		}
		defer func() { _ = client.Destroy(ctx, boxID) }()
		start := time.Now()
		res, err := client.Exec(ctx, boxID, "sh", "-c", "yes 0123456789abcdef0123456789abcdef | head -n 50000")
		if err != nil || res.ExitCode != 0 {
			t.Fatal(err)
		}
		dur := time.Since(start)
		_ = client.Stop(ctx, boxID, false)
		time.Sleep(1500 * time.Millisecond)
		rows := queryClickHouseRows(t, chURL, readerPass, orgID, boxID)
		gaps := 0
		for _, r := range rows {
			if gr, _ := r["gap_reason"].(string); gr != "" {
				gaps++
			}
		}
		runtime.ReadMemStats(&mem)
		t.Logf("BENCH yes_flood_50k: exec_dur=%v ch_rows=%d gap_rows=%d heap_alloc_mb=%.2f",
			dur, len(rows), gaps, float64(mem.HeapAlloc)/1024/1024)
	})

	// Scenario 4: Long no-newline output (256 KiB single stream)
	t.Run("4_long_no_newline", func(t *testing.T) {
		boxID := "bench-longline"
		register(boxID)
		_, _, err := client.Create(ctx, dto.CreateBoxDTO{
			Id: boxID, Image: image, OsUser: "root", MemoryQuota: 0.25, StorageQuota: 1,
			OutboundEnabled: &outboundFalse, OrganizationId: &orgID, Cmd: []string{"sh", "-c", "sleep 60"},
			RuntimeLogs: &dto.RuntimeLogsPolicyDTO{MainEnabled: true, ExecEnabled: true, Epoch: 1},
		})
		if err != nil {
			t.Fatal(err)
		}
		defer func() { _ = client.Destroy(ctx, boxID) }()
		start := time.Now()
		res, err := client.Exec(ctx, boxID, "sh", "-c", "head -c 131072 /dev/zero | tr '\\0' 'A'")
		if err != nil || res.ExitCode != 0 {
			t.Fatal(err)
		}
		dur := time.Since(start)
		_ = client.Stop(ctx, boxID, false)
		time.Sleep(1500 * time.Millisecond)
		rows := queryClickHouseRows(t, chURL, readerPass, orgID, boxID)
		truncated := 0
		for _, r := range rows {
			if tr, _ := r["is_truncated"].(bool); tr {
				truncated++
			}
		}
		t.Logf("BENCH long_no_newline_128k: exec_dur=%v ch_rows=%d truncated_rows=%d", dur, len(rows), truncated)
	})

	// Scenario 5: Noisy neighbor + quiet neighbors (1 flood + 2 quiet boxes)
	t.Run("5_noisy_and_quiet_neighbors", func(t *testing.T) {
		noisyID := "bench-noisy"
		quiet1 := "bench-quiet-1"
		quiet2 := "bench-quiet-2"
		for _, id := range []string{noisyID, quiet1, quiet2} {
			register(id)
			_, _, err := client.Create(ctx, dto.CreateBoxDTO{
				Id: id, Image: image, OsUser: "root", MemoryQuota: 0.25, StorageQuota: 1,
				OutboundEnabled: &outboundFalse, OrganizationId: &orgID, Cmd: []string{"sh", "-c", "sleep 60"},
				RuntimeLogs: &dto.RuntimeLogsPolicyDTO{MainEnabled: true, ExecEnabled: true, Epoch: 1},
			})
			if err != nil {
				t.Fatal(err)
			}
			defer func(bid string) { _ = client.Destroy(ctx, bid) }(id)
		}
		var wg sync.WaitGroup
		wg.Add(1)
		go func() {
			defer wg.Done()
			_, _ = client.Exec(ctx, noisyID, "sh", "-c", "yes noisy_flood_payload_0123456789 | head -n 40000")
		}()
		p50q1, p99q1 := measureExecLatencies(quiet1, 10)
		p50q2, p99q2 := measureExecLatencies(quiet2, 10)
		wg.Wait()
		for _, id := range []string{noisyID, quiet1, quiet2} {
			_ = client.Stop(ctx, id, false)
		}
		time.Sleep(1500 * time.Millisecond)
		q1Rows := queryClickHouseRows(t, chURL, readerPass, orgID, quiet1)
		q2Rows := queryClickHouseRows(t, chURL, readerPass, orgID, quiet2)
		t.Logf("BENCH noisy_neighbor: quiet1(p50=%v p99=%v rows=%d) quiet2(p50=%v p99=%v rows=%d)",
			p50q1, p99q1, len(q1Rows), p50q2, p99q2, len(q2Rows))
	})

	// Scenario 6: Collector continuously blocked (503) -> Box create/exec/stop remain non-blocking.
	t.Run("6_collector_blocked", func(t *testing.T) {
		blockCollector.Store(true)
		defer blockCollector.Store(false)

		boxID := "bench-blocked"
		register(boxID)
		createStart := time.Now()
		_, _, err := client.Create(ctx, dto.CreateBoxDTO{
			Id: boxID, Image: image, OsUser: "root", MemoryQuota: 0.25, StorageQuota: 1,
			OutboundEnabled: &outboundFalse, OrganizationId: &orgID, Cmd: []string{"sh", "-c", "echo BLOCKED_MAIN; sleep 60"},
			RuntimeLogs: &dto.RuntimeLogsPolicyDTO{MainEnabled: true, ExecEnabled: true, Epoch: 1},
		})
		if err != nil {
			t.Fatal(err)
		}
		createDur := time.Since(createStart)
		defer func() { _ = client.Destroy(ctx, boxID) }()
		p50, p99 := measureExecLatencies(boxID, 10)
		stopStart := time.Now()
		if err := client.Stop(ctx, boxID, false); err != nil {
			t.Fatal(err)
		}
		stopDur := time.Since(stopStart)
		t.Logf("BENCH collector_blocked: create=%v exec_p50=%v exec_p99=%v stop=%v", createDur, p50, p99, stopDur)
	})
}
