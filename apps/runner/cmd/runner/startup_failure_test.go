// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package main

import (
	"bytes"
	"context"
	"encoding/pem"
	"errors"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"testing"
	"time"

	"github.com/boxlite-ai/runner/cmd/runner/config"
	"github.com/boxlite-ai/runner/pkg/runner"
)

// main exits the process and installs global config, telemetry and signal handlers.
func TestRunnerStartupFailures(t *testing.T) {
	if os.Getenv("BOXLITE_TEST_STARTUP_CHILD") == "1" {
		config.DEFAULT_API_PORT = 0 // Let the OS bind an ephemeral port for the TLS case.
		if os.Getenv("BOXLITE_TEST_PREINITIALIZE") == "1" {
			if _, err := runner.GetInstance(&runner.RunnerInstanceConfig{}); err != nil {
				t.Fatal(err)
			}
		}
		main()
		return
	}

	t.Run("missing token", func(t *testing.T) {
		checkStartupFailure(t, 2, "Failed to get config", "BOXLITE_RUNNER_TOKEN or API_TOKEN is required", "BOXLITE_RUNNER_TOKEN=")
	})
	t.Run("exporter TLS mismatch", func(t *testing.T) {
		server := httptest.NewTLSServer(nil)
		defer server.Close()
		cert := filepath.Join(t.TempDir(), "ca.pem")
		if err := os.WriteFile(cert, pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: server.Certificate().Raw}), 0600); err != nil {
			t.Fatal(err)
		}
		for _, tc := range []struct{ flag, message string }{
			{"OTEL_LOGGING_ENABLED=true", "Failed to initialize logger"},
			{"OTEL_TRACING_ENABLED=true", "Failed to initialize tracer"},
		} {
			checkStartupFailure(t, 2, tc.message, "TLS", tc.flag, "OTEL_EXPORTER_OTLP_CERTIFICATE="+cert,
				"OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:0", "BOXLITE_KERNEL_PATH=relative")
		}
	})
	t.Run("client validation flushes telemetry", func(t *testing.T) {
		var exported atomic.Bool
		collector := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			if r.Method != http.MethodPost || r.URL.Path != "/v1/logs" || r.Header.Get("X-Tenant") != "local" {
				t.Errorf("unexpected telemetry request: %s %s tenant=%q", r.Method, r.URL.Path, r.Header.Get("X-Tenant"))
			}
			body, err := io.ReadAll(r.Body)
			if err != nil {
				t.Error(err)
			}
			if bytes.Contains(body, []byte("Error creating BoxLite client")) {
				exported.Store(true)
			}
			w.Header().Set("Content-Type", "application/x-protobuf")
		}))
		defer collector.Close()
		checkStartupFailure(t, 2, "Error creating BoxLite client", "BOXLITE_KERNEL_PATH must be absolute",
			"BOXLITE_KERNEL_PATH=relative", "OTEL_LOGGING_ENABLED=true", "OTEL_TRACING_ENABLED=true",
			"OTEL_EXPORTER_OTLP_ENDPOINT="+collector.URL, "OTEL_EXPORTER_OTLP_HEADERS=X-Tenant=local")
		if !exported.Load() {
			t.Error("runner exited without exporting the startup failure")
		}
	})
	t.Run("empty runtime", func(t *testing.T) {
		requireEmptyRuntime(t)
		t.Run("invalid reporter URL", func(t *testing.T) {
			control, check := startupWithInventory(t)
			url := strings.Replace(control.URL, "http://", "http://user@", 1)
			check(2, "Failed to initialize CPU incident reporter", "invalid CPU incident API base URL", "BOXLITE_API_URL="+url)
		})
		t.Run("duplicate instance", func(t *testing.T) {
			_, check := startupWithInventory(t)
			check(2, "Failed to initialize runner instance", "already initialized", "BOXLITE_TEST_PREINITIALIZE=1")
		})
		t.Run("occupied port", func(t *testing.T) {
			control, check := startupWithInventory(t)
			port := control.Listener.Addr().(*net.TCPAddr).Port
			check(1, "API server error", "already in use", "API_PORT="+strconv.Itoa(port))
		})
		t.Run("missing TLS certificate after bind", func(t *testing.T) {
			_, check := startupWithInventory(t)
			check(1, "API server error", "missing.crt", "API_VERSION=1", "ENABLE_TLS=true", "TLS_CERT_FILE=missing.crt")
		})
	})
}

func startupCommand(t *testing.T, env ...string) *exec.Cmd {
	t.Helper()
	ctx, cancel := context.WithTimeout(t.Context(), 20*time.Second)
	t.Cleanup(cancel)
	cmd := exec.CommandContext(ctx, os.Args[0], "-test.run=^TestRunnerStartupFailures$")
	cmd.Dir = t.TempDir()
	cmd.Env = append([]string{
		"BOXLITE_TEST_STARTUP_CHILD=1", "BOXLITE_LISTEN_HOST=127.0.0.1", "RUNNER_DOMAIN=localhost",
		"BOXLITE_API_URL=http://127.0.0.1:0", "BOXLITE_RUNNER_TOKEN=test-token",
		"HOME=" + cmd.Dir, "BOXLITE_HOME_DIR=" + filepath.Join(cmd.Dir, "boxes"),
		"RUNNER_DATA_DISK_DEVICE=" + filepath.Join(cmd.Dir, "absent"),
		"BOXLITE_RUNTIME_DIR=" + os.Getenv("BOXLITE_RUNTIME_DIR"), "PATH=" + os.Getenv("PATH"),
		"GOCOVERDIR=" + os.Getenv("GOCOVERDIR"),
	}, env...)
	return cmd
}

func checkStartupFailure(t *testing.T, code int, message, cause string, env ...string) {
	t.Helper()
	cmd := startupCommand(t, env...)
	output, err := cmd.CombinedOutput()
	assertStartupFailure(t, code, message, cause, output, err)
}

func startupWithInventory(t *testing.T) (*httptest.Server, func(code int, message, cause string, env ...string)) {
	t.Helper()
	// The initial inventory read runs asynchronously. Hold the fatal log write
	// until the first box sync request proves ListInfo has returned. Otherwise
	// the deferred native Close can race the read and crash the child process.
	r, w, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { r.Close(); w.Close() })
	fd := int(w.Fd())
	if err := syscall.SetNonblock(fd, true); err != nil {
		t.Fatal(err)
	}
	var padding int64
	buf := make([]byte, 512)
	for {
		n, err := syscall.Write(fd, buf)
		if err == syscall.EAGAIN {
			break
		}
		if err != nil {
			t.Fatal(err)
		}
		padding += int64(n)
	}
	if err := syscall.SetNonblock(fd, false); err != nil {
		t.Fatal(err)
	}
	var first sync.Once
	control := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, req *http.Request) {
		if req.Method != http.MethodGet || req.URL.Path != "/box/for-runner" {
			t.Errorf("unexpected request before startup: %s %s", req.Method, req.URL.Path)
		}
		first.Do(func() {
			if _, err := io.CopyN(io.Discard, r, padding); err != nil {
				t.Error(err)
			}
		})
		w.Header().Set("Content-Type", "application/json")
		io.WriteString(w, "[]")
	}))
	t.Cleanup(control.Close)
	return control, func(code int, message, cause string, env ...string) {
		t.Helper()
		cmd := startupCommand(t, "LOG_LEVEL=error", "BOXLITE_API_URL="+control.URL)
		cmd.Env = append(cmd.Env, env...)
		var stderr bytes.Buffer
		cmd.Stdout, cmd.Stderr = w, &stderr
		err := cmd.Run()
		w.Close()
		output, readErr := io.ReadAll(r)
		if readErr != nil {
			t.Fatal(readErr)
		}
		assertStartupFailure(t, code, message, cause, append(bytes.TrimLeft(output, "\x00"), stderr.Bytes()...), err)
	}
}

func assertStartupFailure(t *testing.T, code int, message, cause string, output []byte, err error) {
	t.Helper()
	var exit *exec.ExitError
	if !errors.As(err, &exit) || exit.ExitCode() != code || !bytes.Contains(output, []byte(message)) || !bytes.Contains(output, []byte(cause)) {
		t.Fatalf("want exit %d with %q and %q, got %v:\n%s", code, message, cause, err, output)
	}
}
