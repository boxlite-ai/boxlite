// SPDX-License-Identifier: AGPL-3.0-only

package boxmetrics

import (
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"strings"
	"testing"
	"time"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	metrics "go.opentelemetry.io/proto/otlp/metrics/v1"
	"google.golang.org/protobuf/proto"
)

// Use an isolated local ClickHouse with the Box schema installed.
func TestBoxMetricPipeline(t *testing.T) {
	port := os.Getenv("BOX_METRIC_TEST_CLICKHOUSE_PORT")
	if port == "" {
		t.Skip("set BOX_METRIC_TEST_CLICKHOUSE_PORT to run with the built Collector")
	}
	if _, err := net.LookupPort("tcp", port); err != nil {
		t.Fatal(err)
	}
	ck := "http://127.0.0.1:" + port
	org := fmt.Sprintf("test-%d", time.Now().UnixNano())
	api := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != "Bearer test" || r.URL.Path != "/runners/me/box-metric-owners" {
			w.WriteHeader(403)
			return
		}
		fmt.Fprintf(w, `{"abcdefgh1234":"%s"}`, org)
	}))
	defer api.Close()
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	addr := listener.Addr().String()
	listener.Close()
	const root = "../../../"
	yaml, err := os.ReadFile(root + "otel-collector/config.yaml")
	if err != nil {
		t.Fatal(err)
	}
	config := strings.NewReplacer("0.0.0.0:4318", addr, "0.0.0.0:13133", "127.0.0.1:0", "0.0.0.0:13132", "127.0.0.1:0", "${env:CLICKHOUSE_PASSWORD:-unused}", `""`).Replace(string(yaml))
	path := t.TempDir() + "/config.yaml"
	if err := os.WriteFile(path, []byte(config), 0600); err != nil {
		t.Fatal(err)
	}
	cmd := exec.CommandContext(t.Context(), root+"dist/apps/otel-collector/boxlite-otel-collector", "--config", path)
	cmd.Env = []string{"BOXLITE_API_URL=" + api.URL, "CLICKHOUSE_ENDPOINT=" + ck}
	cmd.Stderr = os.Stderr
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	defer func() { cmd.Process.Kill(); cmd.Wait() }()
	cpu, used, total, rx, tx := 12.5, uint64(10), uint64(20), uint64(30), uint64(40)
	reading := sdk.BoxMetricsResponse{CPUPercent: &cpu, MemoryBytes: &used, MemoryTotalBytes: &total, DiskUsedBytes: &used, DiskTotalBytes: &total, NetworkBytesSent: &rx, NetworkBytesRecv: &tx}
	data, err := proto.Marshal(&metrics.MetricsData{ResourceMetrics: []*metrics.ResourceMetrics{encode("abcdefgh1234", reading, time.Now())}})
	if err != nil {
		t.Fatal(err)
	}
	if err := deliver(t.Context(), "http://"+addr, "test", data); err != nil {
		t.Fatal(err)
	}
	resp, err := http.Post(ck, "text/plain", strings.NewReader("SELECT cpu_percent,memory_bytes,memory_total_bytes,disk_used_bytes,disk_total_bytes,network_bytes_sent,network_bytes_received FROM otel.box_metric WHERE organization_id='"+org+"' AND box_id='abcdefgh1234'"))
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	body, err := io.ReadAll(resp.Body)
	if err != nil || string(body) != "12.5\t10\t20\t10\t20\t30\t40\n" {
		t.Fatalf("stored sample: %q, %v", body, err)
	}
}
