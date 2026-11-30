// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"sync/atomic"
	"syscall"
	"testing"
	"time"

	api "github.com/boxlite-ai/boxlite/libs/api-client-go"
	sdk "github.com/boxlite-ai/boxlite/sdks/go"
)

func TestRunnerDrainsPollOnSIGTERM(t *testing.T) {
	if os.Getenv("BOXLITE_TEST_RUNNER_CHILD") == "1" {
		main()
		return
	}
	// Runner startup requires a native runtime even when the box inventory is empty.
	probe, err := sdk.NewRuntime(sdk.WithHomeDir(t.TempDir()))
	if err != nil {
		var nativeErr *sdk.Error
		if errors.As(err, &nativeErr) && nativeErr.Code == sdk.ErrUnsupported && os.Getenv("BOXLITE_REQUIRE_RUNNER_SHUTDOWN_TEST") != "1" {
			t.Skipf("host virtualization unavailable: %v", err)
		}
		t.Fatalf("initialize runtime for the shutdown test: %v", err)
	}
	if err := probe.Close(); err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(t.Context(), 40*time.Second)
	defer cancel()

	job := api.NewJob("start-1", api.JOBTYPE_START_BOX, api.JOBSTATUS_IN_PROGRESS, "BOX", "missing-box", "2026-01-01T00:00:00Z")
	job.SetPayload("{}")
	pollPending, releasePoll := make(chan struct{}), make(chan struct{})
	reported := make(chan api.JobStatus, 1)
	var polls atomic.Int32
	mux := http.NewServeMux()
	mux.HandleFunc("GET /jobs", func(w http.ResponseWriter, _ *http.Request) {
		http.Error(w, "recovery scan unavailable", http.StatusServiceUnavailable)
	})
	mux.HandleFunc("GET /jobs/poll", func(w http.ResponseWriter, r *http.Request) {
		switch polls.Add(1) {
		case 1:
			http.Error(w, "retry this poll", http.StatusServiceUnavailable)
		case 2:
			w.Header().Set("Content-Type", "application/json")
			_ = json.NewEncoder(w).Encode(api.NewPollJobsResponse([]api.Job{*job}))
		case 3:
			close(pollPending)
			select {
			case <-releasePoll:
				http.Error(w, "last poll failed", http.StatusServiceUnavailable)
			case <-r.Context().Done():
			}
		default:
			http.Error(w, "unexpected additional poll", http.StatusServiceUnavailable)
		}
	})
	mux.HandleFunc("POST /jobs/start-1/status", func(w http.ResponseWriter, r *http.Request) {
		var update api.UpdateJobStatus
		if err := json.NewDecoder(r.Body).Decode(&update); err != nil {
			t.Error(err)
		}
		w.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(w).Encode(job)
		reported <- update.Status
	})
	controlPlane := httptest.NewServer(mux)
	defer controlPlane.Close()

	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	address := listener.Addr().(*net.TCPAddr)
	listener.Close()

	// The runner owns process-wide singletons and OS signal handlers.
	runnerHome := t.TempDir()
	cmd := exec.CommandContext(ctx, os.Args[0], "-test.run=^TestRunnerDrainsPollOnSIGTERM$")
	cmd.Dir = runnerHome
	cmd.Env = []string{
		"BOXLITE_TEST_RUNNER_CHILD=1", "BOXLITE_LISTEN_HOST=127.0.0.1",
		"API_PORT=" + strconv.Itoa(address.Port), "RUNNER_DOMAIN=localhost",
		"BOXLITE_API_URL=" + controlPlane.URL, "BOXLITE_RUNNER_TOKEN=local-test",
		"HOME=" + runnerHome, "BOXLITE_HOME_DIR=" + filepath.Join(runnerHome, "boxes"),
		"BOXLITE_RUNTIME_DIR=" + os.Getenv("BOXLITE_RUNTIME_DIR"), "PATH=" + os.Getenv("PATH"),
		"GOCOVERDIR=" + os.Getenv("GOCOVERDIR"),
	}
	var output bytes.Buffer
	cmd.Stdout, cmd.Stderr = &output, &output
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	exited := make(chan struct{})
	var exitErr error
	go func() {
		exitErr = cmd.Wait()
		close(exited)
	}()
	defer func() {
		cancel()
		<-exited
		if t.Failed() {
			t.Log(output.String())
		}
	}()

	select {
	case status := <-reported:
		if status != api.JOBSTATUS_FAILED {
			t.Fatalf("start on missing box reported %s", status)
		}
	case <-exited:
		t.Fatal("runner exited before reporting the job")
	case <-ctx.Done():
		t.Fatal("runner did not report the job")
	}
	select {
	case <-pollPending:
	case <-exited:
		t.Fatal("runner exited before the final poll")
	case <-ctx.Done():
		t.Fatal("runner did not open the final poll")
	}
	// The runner stops its listener after closing intake and before joining the poll.
	waitForListener(t, ctx, address.String(), true)
	if err := cmd.Process.Signal(syscall.SIGTERM); err != nil {
		t.Fatal(err)
	}
	waitForListener(t, ctx, address.String(), false)
	close(releasePoll)
	<-exited
	var status *exec.ExitError
	if !errors.As(exitErr, &status) || status.ExitCode() != 143 {
		t.Fatalf("runner exit = %v, want 143", exitErr)
	}
	if polls.Load() != 3 || !strings.Contains(output.String(), "Final job poll failed during shutdown") {
		t.Fatalf("runner failed to consume its final error before exit (poll count %d)", polls.Load())
	}
}

func waitForListener(t *testing.T, ctx context.Context, address string, listening bool) {
	t.Helper()
	for {
		conn, err := (&net.Dialer{}).DialContext(ctx, "tcp", address)
		if err == nil {
			conn.Close()
		}
		if (err == nil) == listening {
			return
		}
		select {
		case <-ctx.Done():
			t.Fatalf("waiting for listener at %s, want listening=%t: %v", address, listening, ctx.Err())
		case <-time.After(10 * time.Millisecond):
		}
	}
}
