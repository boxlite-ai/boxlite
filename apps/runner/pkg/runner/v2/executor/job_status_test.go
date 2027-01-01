// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package executor

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"testing/synctest"
	"time"

	apiclient "github.com/boxlite-ai/boxlite/libs/api-client-go"
	"github.com/boxlite-ai/runner/pkg/checkpoint"
)

type jobStatusBackend struct {
	*fakeBackend
	stops  int
	starts int
	stop   func(context.Context) error
}

func (b *jobStatusBackend) Stop(ctx context.Context, boxID string, force bool) error {
	b.stops++
	if boxID != testBoxId || force {
		return fmt.Errorf("unexpected stop arguments: %s, force=%v", boxID, force)
	}
	if b.stop != nil {
		return b.stop(ctx)
	}
	return nil
}

func (b *jobStatusBackend) Start(context.Context, string, dto.StartBoxOptions) (string, error) {
	b.starts++
	return "daemon-v1", nil
}

type jobStatusAttempt struct {
	at       time.Time
	deadline time.Time
	method   string
	path     string
	raw      []byte
	body     apiclient.UpdateJobStatus
}

type jobStatusReports struct {
	mu       sync.Mutex
	attempts []jobStatusAttempt
	bodies   map[*http.Request]apiclient.UpdateJobStatus
}

func (r *jobStatusReports) bodyOf(request *http.Request) apiclient.UpdateJobStatus {
	r.mu.Lock()
	defer r.mu.Unlock()
	return r.bodies[request]
}

func (r *jobStatusReports) record(t *testing.T, request *http.Request) int {
	t.Helper()
	raw, err := io.ReadAll(request.Body)
	if err != nil {
		t.Fatal(err)
	}
	var body apiclient.UpdateJobStatus
	if err := json.Unmarshal(raw, &body); err != nil {
		t.Fatalf("invalid terminal report: %v", err)
	}
	deadline, _ := request.Context().Deadline()
	r.mu.Lock()
	defer r.mu.Unlock()
	if r.bodies == nil {
		r.bodies = map[*http.Request]apiclient.UpdateJobStatus{}
	}
	r.bodies[request] = body
	r.attempts = append(r.attempts, jobStatusAttempt{time.Now(), deadline, request.Method, request.URL.Path, raw, body})
	return len(r.attempts)
}

func (r *jobStatusReports) snapshot() []jobStatusAttempt {
	r.mu.Lock()
	defer r.mu.Unlock()
	return append([]jobStatusAttempt(nil), r.attempts...)
}

type jobStatusRoundTripper func(*http.Request) (*http.Response, error)

func (f jobStatusRoundTripper) RoundTrip(request *http.Request) (*http.Response, error) {
	return f(request)
}

func jobStatusResponse(request *http.Request, status int, retryAfter string) (*http.Response, error) {
	body := `{"message":"temporary rejection"}`
	if status == http.StatusOK {
		body = `{"id":"job-1","type":"STOP_BOX","status":"COMPLETED","resourceType":"BOX","resourceId":"box-1","createdAt":"2026-01-01T00:00:00Z"}`
	}
	header := http.Header{"Content-Type": {"application/json"}}
	if retryAfter != "" {
		header.Set("Retry-After", retryAfter)
	}
	return &http.Response{StatusCode: status, Header: header, Body: io.NopCloser(strings.NewReader(body)), Request: request}, nil
}

// The generated client still encodes requests and decodes responses. Only the
// network is scripted, so synctest owns every blocking operation and clock.
func newJobStatusExecutor(t *testing.T, reportCtx context.Context, respond func(*http.Request, int) (*http.Response, error)) (*Executor, *jobStatusBackend, *jobStatusReports) {
	t.Helper()
	reports := &jobStatusReports{}
	config := apiclient.NewConfiguration()
	config.Servers = apiclient.ServerConfigurations{{URL: "http://runner-report.test"}}
	config.HTTPClient = &http.Client{Transport: jobStatusRoundTripper(func(request *http.Request) (*http.Response, error) {
		return respond(request, reports.record(t, request))
	})}
	backend := &jobStatusBackend{fakeBackend: &fakeBackend{calls: &callLog{}}}
	return &Executor{reportCtx: reportCtx, log: slog.New(slog.NewTextHandler(io.Discard, nil)), client: apiclient.NewAPIClient(config), backend: backend}, backend, reports
}

func jobStatusJob() *apiclient.Job {
	job := apiclient.NewJob(testJobId, apiclient.JOBTYPE_STOP_BOX, apiclient.JOBSTATUS_IN_PROGRESS, "BOX", testBoxId, time.Now().Add(-24*time.Hour).Format(time.RFC3339Nano))
	job.SetUpdatedAt(time.Now().Format(time.RFC3339Nano))
	job.SetPayload(`{}`)
	return job
}

// terminalReports drops the heartbeats a long execution sends while it runs.
func terminalReports(attempts []jobStatusAttempt) []jobStatusAttempt {
	terminal := make([]jobStatusAttempt, 0, len(attempts))
	for _, attempt := range attempts {
		if attempt.body.Status != apiclient.JOBSTATUS_IN_PROGRESS {
			terminal = append(terminal, attempt)
		}
	}
	return terminal
}

func heartbeats(attempts []jobStatusAttempt) []jobStatusAttempt {
	beats := make([]jobStatusAttempt, 0, len(attempts))
	for _, attempt := range attempts {
		if attempt.body.Status == apiclient.JOBSTATUS_IN_PROGRESS {
			beats = append(beats, attempt)
		}
	}
	return beats
}

func assertJobStatusReplay(t *testing.T, attempts []jobStatusAttempt, count int, status apiclient.JobStatus) {
	t.Helper()
	attempts = terminalReports(attempts)
	if len(attempts) != count {
		t.Fatalf("terminal reports = %d, want %d", len(attempts), count)
	}
	for i, attempt := range attempts {
		if attempt.method != http.MethodPost || attempt.path != "/jobs/"+testJobId+"/status" || attempt.body.Status != status {
			t.Errorf("attempt %d: %s %s status=%s, want original job and %s", i+1, attempt.method, attempt.path, attempt.body.Status, status)
		}
		if !bytes.Equal(attempt.raw, attempts[0].raw) {
			t.Errorf("attempt %d changed terminal payload: %s != %s", i+1, attempt.raw, attempts[0].raw)
		}
	}
}

func TestJobStatusRetries429(t *testing.T) {
	reports := &jobStatusReports{}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, request *http.Request) {
		attempt := reports.record(t, request)
		w.Header().Set("Content-Type", "application/json")
		if attempt == 1 {
			w.WriteHeader(http.StatusTooManyRequests)
			_, _ = io.WriteString(w, `{"message":"throttled"}`)
			return
		}
		_, _ = io.WriteString(w, `{"id":"job-1","type":"STOP_BOX","status":"COMPLETED","resourceType":"BOX","resourceId":"box-1","createdAt":"2026-01-01T00:00:00Z"}`)
	}))
	defer server.Close()
	config := apiclient.NewConfiguration()
	config.Servers = apiclient.ServerConfigurations{{URL: server.URL}}
	backend := &jobStatusBackend{fakeBackend: &fakeBackend{calls: &callLog{}}}
	executor := &Executor{reportCtx: t.Context(), log: slog.New(slog.NewTextHandler(io.Discard, nil)), client: apiclient.NewAPIClient(config), backend: backend}

	executor.Execute(t.Context(), jobStatusJob())

	assertJobStatusReplay(t, reports.snapshot(), 2, apiclient.JOBSTATUS_COMPLETED)
	if backend.stops != 1 {
		t.Fatalf("Stop calls = %d, want one local execution", backend.stops)
	}
}

func TestJobStatusBackoffBeyondFiveRetries(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		executor, backend, reports := newJobStatusExecutor(t, t.Context(), func(request *http.Request, attempt int) (*http.Response, error) {
			if attempt <= 8 {
				return jobStatusResponse(request, http.StatusTooManyRequests, "")
			}
			return jobStatusResponse(request, http.StatusOK, "")
		})
		executor.Execute(t.Context(), jobStatusJob())
		attempts := reports.snapshot()
		assertJobStatusReplay(t, attempts, 9, apiclient.JOBSTATUS_COMPLETED)
		if backend.stops != 1 {
			t.Fatalf("Stop calls = %d, want 1", backend.stops)
		}
		nominal := []time.Duration{time.Second, 2 * time.Second, 4 * time.Second, 8 * time.Second, 16 * time.Second, 30 * time.Second, 30 * time.Second, 30 * time.Second}
		jittered := false
		for i, maximum := range nominal {
			wait := attempts[i+1].at.Sub(attempts[i].at)
			if wait < maximum/2 || wait > maximum {
				t.Errorf("retry %d wait = %s, want [%s, %s]", i+1, wait, maximum/2, maximum)
			}
			jittered = jittered || wait < maximum
		}
		if !jittered {
			t.Error("every fallback used its nominal interval; want jitter")
		}
	})
}

func TestJobStatusPreservesTerminalResult(t *testing.T) {
	for _, failed := range []bool{false, true} {
		t.Run(map[bool]string{false: "metadata", true: "failed-error"}[failed], func(t *testing.T) {
			synctest.Test(t, func(t *testing.T) {
				executor, backend, reports := newJobStatusExecutor(t, t.Context(), func(request *http.Request, attempt int) (*http.Response, error) {
					if attempt == 1 {
						return jobStatusResponse(request, http.StatusTooManyRequests, "")
					}
					return jobStatusResponse(request, http.StatusOK, "")
				})
				job := jobStatusJob()
				status := apiclient.JOBSTATUS_COMPLETED
				if failed {
					backend.stop = func(context.Context) error { return errors.New("native stop refused") }
					status = apiclient.JOBSTATUS_FAILED
				} else {
					job.Type = apiclient.JOBTYPE_START_BOX
				}
				executor.Execute(t.Context(), job)
				attempts := reports.snapshot()
				assertJobStatusReplay(t, attempts, 2, status)
				if failed {
					if backend.stops != 1 || !strings.Contains(attempts[0].body.GetErrorMessage(), "native stop refused") || attempts[0].body.ResultMetadata != nil {
						t.Fatalf("failed execution was changed or repeated: stops=%d report=%s", backend.stops, attempts[0].raw)
					}
				} else if backend.starts != 1 || !strings.Contains(attempts[0].body.GetResultMetadata(), "daemon-v1") || attempts[0].body.ErrorMessage != nil {
					t.Fatalf("successful metadata was lost or execution repeated: starts=%d report=%s", backend.starts, attempts[0].raw)
				}
			})
		})
	}
}

func TestJobStatusPermanentClientErrors(t *testing.T) {
	for _, status := range []int{400, 401, 403, 404, 408, 409} {
		t.Run(fmt.Sprint(status), func(t *testing.T) {
			synctest.Test(t, func(t *testing.T) {
				executor, backend, reports := newJobStatusExecutor(t, t.Context(), func(request *http.Request, _ int) (*http.Response, error) {
					return jobStatusResponse(request, status, "1")
				})
				started := time.Now()
				executor.Execute(t.Context(), jobStatusJob())
				assertJobStatusReplay(t, reports.snapshot(), 1, apiclient.JOBSTATUS_COMPLETED)
				if backend.stops != 1 || time.Since(started) != 0 {
					t.Fatalf("permanent rejection retried or waited: stops=%d elapsed=%s", backend.stops, time.Since(started))
				}
			})
		})
	}
}

func TestJobStatusTransportAndServerRecovery(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		executor, backend, reports := newJobStatusExecutor(t, t.Context(), func(request *http.Request, attempt int) (*http.Response, error) {
			switch attempt {
			case 1:
				return nil, errors.New("connection reset")
			case 2:
				return jobStatusResponse(request, http.StatusServiceUnavailable, "")
			default:
				return jobStatusResponse(request, http.StatusOK, "")
			}
		})
		executor.Execute(t.Context(), jobStatusJob())
		assertJobStatusReplay(t, reports.snapshot(), 3, apiclient.JOBSTATUS_COMPLETED)
		if backend.stops != 1 {
			t.Fatalf("Stop calls = %d, want 1", backend.stops)
		}
	})
}

func TestJobStatusRetryAfter(t *testing.T) {
	for _, tc := range []struct {
		name   string
		header func(time.Time) string
		wait   time.Duration
	}{
		{"seconds", func(time.Time) string { return "3" }, 3 * time.Second},
		{"above-backoff-cap", func(time.Time) string { return "45" }, 45 * time.Second},
		{"http-date", func(now time.Time) string { return now.Add(17 * time.Second).UTC().Format(http.TimeFormat) }, 17 * time.Second},
		{"missing", func(time.Time) string { return "" }, 0},
		{"malformed", func(time.Time) string { return "later" }, 0},
		{"negative", func(time.Time) string { return "-1" }, 0},
		{"duration-overflow", func(time.Time) string { return "9223372037" }, 0},
		{"integer-overflow", func(time.Time) string { return "999999999999999999999999999999" }, 0},
		{"zero", func(time.Time) string { return "0" }, 0},
		{"past-date", func(now time.Time) string { return now.Add(-time.Minute).UTC().Format(http.TimeFormat) }, 0},
	} {
		t.Run(tc.name, func(t *testing.T) {
			synctest.Test(t, func(t *testing.T) {
				executor, _, reports := newJobStatusExecutor(t, t.Context(), func(request *http.Request, attempt int) (*http.Response, error) {
					if attempt == 1 {
						return jobStatusResponse(request, http.StatusTooManyRequests, tc.header(time.Now()))
					}
					return jobStatusResponse(request, http.StatusOK, "")
				})
				executor.Execute(t.Context(), jobStatusJob())
				attempts := reports.snapshot()
				assertJobStatusReplay(t, attempts, 2, apiclient.JOBSTATUS_COMPLETED)
				wait := attempts[1].at.Sub(attempts[0].at)
				if tc.wait > 0 {
					if wait != tc.wait {
						t.Fatalf("Retry-After wait = %s, want %s", wait, tc.wait)
					}
				} else if wait < 500*time.Millisecond || wait > time.Second {
					t.Fatalf("fallback wait = %s, want [500ms, 1s]", wait)
				}
			})
		})
	}
}

func TestJobStatusExecutionConsumesStaleBudget(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		claimed := time.Now()
		executor, backend, reports := newJobStatusExecutor(t, t.Context(), func(request *http.Request, _ int) (*http.Response, error) {
			return jobStatusResponse(request, http.StatusServiceUnavailable, "60")
		})
		backend.stop = func(context.Context) error { time.Sleep(2 * time.Minute); return nil }
		job := jobStatusJob()
		executor.Execute(t.Context(), job)
		attempts := reports.snapshot()
		assertJobStatusReplay(t, attempts, 8, apiclient.JOBSTATUS_COMPLETED)
		deadline := claimed.Add(10*time.Minute - 5*time.Second)
		if !attempts[0].at.Equal(claimed.Add(2*time.Minute)) || time.Now().After(deadline) {
			t.Fatalf("execution reset reporting lifetime: first=%s elapsed=%s", attempts[0].at.Sub(claimed), time.Since(claimed))
		}
		for _, attempt := range attempts {
			if attempt.deadline.IsZero() || attempt.deadline.After(deadline) || !attempt.at.Before(deadline) {
				t.Errorf("attempt escaped fixed stale budget: at=%s deadline=%s", attempt.at, attempt.deadline)
			}
		}
	})
}

// A job whose budget already ran out keeps running to the end and still
// reports its result once, within a short late window: the API decides whether
// the attempt is still open. A heartbeat on such a job is refused locally.
func TestJobStatusExpiredDeadlineReportsOnceLate(t *testing.T) {
	for _, execution := range []time.Duration{0, 2 * time.Minute} {
		t.Run(execution.String(), func(t *testing.T) {
			synctest.Test(t, func(t *testing.T) {
				executor, backend, reports := newJobStatusExecutor(t, t.Context(), func(request *http.Request, _ int) (*http.Response, error) {
					return jobStatusResponse(request, http.StatusConflict, "")
				})
				job := jobStatusJob()
				job.SetUpdatedAt(time.Now().Add(-10*time.Minute + 5*time.Second).Format(time.RFC3339Nano))
				backend.stop = func(context.Context) error { time.Sleep(execution); return nil }
				executor.Execute(t.Context(), job)
				attempts := reports.snapshot()
				if len(heartbeats(attempts)) != 0 || len(attempts) != 1 || backend.stops != 1 {
					t.Fatalf("expired job: reports=%d stops=%d, want 1 late report and 1 stop", len(attempts), backend.stops)
				}
				// A refused late report is not retried: the job is settled on the API side.
				if !attempts[0].deadline.After(attempts[0].at) || attempts[0].deadline.Sub(attempts[0].at) > lateReportBudget {
					t.Errorf("late report escaped its window: at=%s deadline=%s", attempts[0].at, attempts[0].deadline)
				}
			})
		})
	}
}

// Even when renewal fails, the terminal report must reach the API once.
func TestStopReportAcrossStaleBoundary(t *testing.T) {
	for _, elapsed := range []time.Duration{594 * time.Second, 595 * time.Second, 596 * time.Second, 604825 * time.Millisecond} {
		t.Run(elapsed.String(), func(t *testing.T) {
			synctest.Test(t, func(t *testing.T) {
				start := time.Now()
				executor, backend, reports := newJobStatusExecutor(t, t.Context(), func(request *http.Request, attempt int) (*http.Response, error) {
					if attempt == 1 {
						return jobStatusResponse(request, http.StatusConflict, "")
					}
					return jobStatusResponse(request, http.StatusServiceUnavailable, "60")
				})
				backend.stop = func(context.Context) error { time.Sleep(elapsed); return nil }
				executor.Execute(t.Context(), jobStatusJob())
				terminal := terminalReports(reports.snapshot())
				if len(terminal) != 1 || terminal[0].body.Status != apiclient.JOBSTATUS_COMPLETED || terminal[0].at.Sub(start) != elapsed {
					t.Fatalf("expected one completion at %s, got %v", elapsed, terminal)
				}
				if elapsed >= 595*time.Second && time.Since(start) != elapsed {
					t.Fatal("late report waited for retry backoff")
				}
			})
		})
	}
}

func TestJobHeartbeatRenewsReportDeadline(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		claimed := time.Now()
		var reports *jobStatusReports
		var logs bytes.Buffer
		executor, backend, reports := newJobStatusExecutor(t, t.Context(), func(request *http.Request, _ int) (*http.Response, error) {
			response, _ := jobStatusResponse(request, http.StatusOK, "")
			if reports.bodyOf(request).Status == apiclient.JOBSTATUS_IN_PROGRESS {
				// The API stamps the heartbeat with the time it renewed the job for.
				response.Body = io.NopCloser(strings.NewReader(`{"id":"job-1","type":"STOP_BOX","status":"IN_PROGRESS","resourceType":"BOX","resourceId":"box-1","createdAt":"2026-01-01T00:00:00Z","updatedAt":"` + time.Now().Format(time.RFC3339Nano) + `"}`))
			}
			return response, nil
		})
		executor.log = slog.New(slog.NewTextHandler(&logs, nil))
		// Longer than the budget the claim came with: only renewed heartbeats
		// keep the result inside its reporting window.
		backend.stop = func(context.Context) error { time.Sleep(11 * time.Minute); return nil }
		executor.Execute(t.Context(), jobStatusJob())
		attempts := reports.snapshot()
		beats := heartbeats(attempts)
		if len(beats) != 5 {
			var ats []time.Duration
			for _, beat := range beats {
				ats = append(ats, beat.at.Sub(claimed))
			}
			t.Fatalf("heartbeats at %v, want one every two minutes from +2m to +10m", ats)
		}
		for i, beat := range beats {
			if want := claimed.Add(time.Duration(i+1) * 2 * time.Minute); !beat.at.Equal(want) {
				t.Errorf("heartbeat %d at %s, want %s", i+1, beat.at.Sub(claimed), want.Sub(claimed))
			}
			if beat.body.ErrorMessage != nil || beat.body.ResultMetadata != nil {
				t.Errorf("heartbeat carries a result: %s", beat.raw)
			}
		}
		terminal := terminalReports(attempts)
		if len(terminal) != 1 || !terminal[0].at.Equal(claimed.Add(11*time.Minute)) || backend.stops != 1 {
			t.Fatalf("terminal reports = %d stops = %d, want one result when the stop finishes", len(terminal), backend.stops)
		}
		if strings.Contains(logs.String(), "past its budget") || strings.Contains(logs.String(), "heartbeat failed") {
			t.Fatalf("renewed job fell back to a late report:\n%s", logs.String())
		}
	})
}

// A heartbeat the API refuses for good means the attempt is no longer open on
// that side. It is not retried, and the local work still finishes and reports
// once: the API decides whether that result may land.
func TestJobHeartbeatRefusalDoesNotStopLocalWork(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		executor, backend, reports := newJobStatusExecutor(t, t.Context(), func(request *http.Request, _ int) (*http.Response, error) {
			return jobStatusResponse(request, http.StatusConflict, "")
		})
		backend.stop = func(context.Context) error { time.Sleep(6 * time.Minute); return nil }
		executor.Execute(t.Context(), jobStatusJob())
		attempts := reports.snapshot()
		if beats := heartbeats(attempts); len(beats) != 1 || !beats[0].at.Equal(time.Now().Add(-4*time.Minute)) {
			t.Fatalf("refused heartbeats = %d, want exactly one at +2m", len(beats))
		}
		if terminal := terminalReports(attempts); len(terminal) != 1 || backend.stops != 1 {
			t.Fatalf("terminal reports = %d stops = %d, want one result after the local stop finished", len(terminal), backend.stops)
		}
	})
}

func TestJobStatusRetryAfterCannotExceedRemainingBudget(t *testing.T) {
	for _, wait := range []string{"5", "45"} {
		t.Run(wait, func(t *testing.T) {
			synctest.Test(t, func(t *testing.T) {
				executor, _, reports := newJobStatusExecutor(t, t.Context(), func(request *http.Request, _ int) (*http.Response, error) {
					return jobStatusResponse(request, http.StatusTooManyRequests, wait)
				})
				job := jobStatusJob()
				job.SetUpdatedAt(time.Now().Add(-590 * time.Second).Format(time.RFC3339Nano))
				started := time.Now()
				executor.Execute(t.Context(), job)
				assertJobStatusReplay(t, reports.snapshot(), 1, apiclient.JOBSTATUS_COMPLETED)
				if time.Since(started) > 5*time.Second {
					t.Fatalf("reporting outlived remaining budget: %s", time.Since(started))
				}
			})
		})
	}
}

func TestJobStatusUnavailableTimestampAllowsOneBoundedAttempt(t *testing.T) {
	for _, timestamp := range []string{"", "not-a-timestamp"} {
		t.Run(map[bool]string{true: "missing", false: "invalid"}[timestamp == ""], func(t *testing.T) {
			synctest.Test(t, func(t *testing.T) {
				executor, _, reports := newJobStatusExecutor(t, t.Context(), func(request *http.Request, _ int) (*http.Response, error) {
					return jobStatusResponse(request, http.StatusServiceUnavailable, "")
				})
				job := jobStatusJob()
				job.CreatedAt = time.Now().Format(time.RFC3339Nano)
				job.UpdatedAt = nil
				if timestamp != "" {
					job.SetUpdatedAt(timestamp)
				}
				executor.Execute(t.Context(), job)
				attempts := reports.snapshot()
				assertJobStatusReplay(t, attempts, 1, apiclient.JOBSTATUS_COMPLETED)
				if timeout := attempts[0].deadline.Sub(attempts[0].at); timeout <= 0 || timeout > 10*time.Second {
					t.Fatalf("timestamp fallback request timeout = %s, want (0, 10s]", timeout)
				}
			})
		})
	}
}

func TestJobStatusRequestTimeoutConsumesRemainingBudget(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		started := time.Now()
		executor, backend, reports := newJobStatusExecutor(t, t.Context(), func(request *http.Request, attempt int) (*http.Response, error) {
			if _, ok := request.Context().Deadline(); !ok || attempt > 3 {
				t.Error("stalled request has no finite reporting timeout or exceeded budget")
				return jobStatusResponse(request, http.StatusOK, "")
			}
			<-request.Context().Done()
			return nil, request.Context().Err()
		})
		job := jobStatusJob()
		job.SetUpdatedAt(started.Add(-570 * time.Second).Format(time.RFC3339Nano))
		executor.Execute(t.Context(), job)
		attempts := reports.snapshot()
		assertJobStatusReplay(t, attempts, 3, apiclient.JOBSTATUS_COMPLETED)
		deadline := started.Add(25 * time.Second)
		for i, attempt := range attempts {
			timeout := attempt.deadline.Sub(attempt.at)
			if timeout <= 0 || timeout > 10*time.Second || attempt.deadline.After(deadline) {
				t.Errorf("attempt %d timeout=%s deadline=%s, outside shared budget", i+1, timeout, attempt.deadline)
			}
		}
		if !attempts[2].deadline.Equal(deadline) || time.Since(started) != 25*time.Second || backend.stops != 1 {
			t.Fatalf("request time reset allowance: last deadline=%s elapsed=%s stops=%d", attempts[2].deadline, time.Since(started), backend.stops)
		}
	})
}

func TestJobStatusEarlierReportingDeadline(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		started := time.Now()
		reportCtx, cancel := context.WithTimeout(t.Context(), 3*time.Second)
		defer cancel()
		executor, _, reports := newJobStatusExecutor(t, reportCtx, func(request *http.Request, _ int) (*http.Response, error) {
			<-request.Context().Done()
			return nil, request.Context().Err()
		})
		executor.Execute(t.Context(), jobStatusJob())
		attempts := reports.snapshot()
		assertJobStatusReplay(t, attempts, 1, apiclient.JOBSTATUS_COMPLETED)
		if !attempts[0].deadline.Equal(started.Add(3*time.Second)) || time.Since(started) != 3*time.Second {
			t.Fatalf("earlier reporting deadline ignored: deadline=%s elapsed=%s", attempts[0].deadline, time.Since(started))
		}
	})
}

func TestJobStatusReportingCancellation(t *testing.T) {
	for _, inflight := range []bool{false, true} {
		t.Run(map[bool]string{false: "retry-wait", true: "in-flight"}[inflight], func(t *testing.T) {
			synctest.Test(t, func(t *testing.T) {
				reportCtx, cancel := context.WithCancel(t.Context())
				defer cancel()
				executor, _, reports := newJobStatusExecutor(t, reportCtx, func(request *http.Request, _ int) (*http.Response, error) {
					if inflight {
						<-request.Context().Done()
						return nil, request.Context().Err()
					}
					return jobStatusResponse(request, http.StatusTooManyRequests, "45")
				})
				started := time.Now()
				canceled := make(chan struct{})
				go func() {
					time.Sleep(250 * time.Millisecond)
					cancel()
					close(canceled)
				}()
				executor.Execute(t.Context(), jobStatusJob())
				elapsed := time.Since(started)
				<-canceled
				assertJobStatusReplay(t, reports.snapshot(), 1, apiclient.JOBSTATUS_COMPLETED)
				if elapsed != 250*time.Millisecond {
					t.Fatalf("reporting cancellation returned after %s, want 250ms", elapsed)
				}
			})
		})
	}
}

func TestJobStatusExecutionCancellationCanStillReport(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		executionCtx, cancel := context.WithCancel(t.Context())
		defer cancel()
		executor, backend, reports := newJobStatusExecutor(t, t.Context(), func(request *http.Request, _ int) (*http.Response, error) {
			if request.Context().Err() != nil {
				t.Error("execution cancellation leaked into reporting")
			}
			return jobStatusResponse(request, http.StatusOK, "")
		})
		backend.stop = func(ctx context.Context) error { cancel(); return ctx.Err() }
		executor.Execute(executionCtx, jobStatusJob())
		attempts := reports.snapshot()
		assertJobStatusReplay(t, attempts, 1, apiclient.JOBSTATUS_FAILED)
		if backend.stops != 1 || !strings.Contains(attempts[0].body.GetErrorMessage(), context.Canceled.Error()) {
			t.Fatalf("canceled execution report = %s, stops=%d", attempts[0].raw, backend.stops)
		}
	})
}

func TestJobStatusCheckpointAcknowledgesAfterRetry(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		executor, _, reports := newJobStatusExecutor(t, t.Context(), func(request *http.Request, _ int) (*http.Response, error) {
			return jobStatusResponse(request, http.StatusOK, "")
		})
		calls := &callLog{}
		backend := &checkpointBackend{fakeBackend: &fakeBackend{calls: calls, exportedArchiveName: "capture.boxlite"}}
		store := &fakeArchiveStore{calls: calls}
		executor.backend = backend
		executor.archiveStore = store
		executor.checkpointWorkDir = t.TempDir()
		export := jobStatusJob()
		export.Id = "7932099c-63e5-4a5a-8a80-c01cef011a41"
		export.Type = apiclient.JOBTYPE_EXPORT_CHECKPOINT
		export.SetPayload(`{"checkpointId":"604ca51b-cf43-4160-9578-71231b570ef7","arcPath":"gs://bucket/checkpoint.boxlite"}`)
		executor.Execute(t.Context(), export)
		attempts := reports.snapshot()
		if len(attempts) != 1 || attempts[0].body.Status != apiclient.JOBSTATUS_COMPLETED {
			t.Fatalf("checkpoint export reports: %+v", attempts)
		}
		var artifact checkpoint.Artifact
		if err := json.Unmarshal([]byte(attempts[0].body.GetResultMetadata()), &artifact); err != nil {
			t.Fatal(err)
		}
		archive := filepath.Join(executor.checkpointWorkDir, artifact.CheckpointID, artifact.ExportJobID, "archive.boxlite")
		upload := uploadJob(t, artifact)
		upload.SetUpdatedAt(time.Now().Format(time.RFC3339Nano))
		uploadReports := &jobStatusReports{}
		config := apiclient.NewConfiguration()
		config.HTTPClient = &http.Client{Transport: jobStatusRoundTripper(func(request *http.Request) (*http.Response, error) {
			attempt := uploadReports.record(t, request)
			if _, err := os.Stat(archive); err != nil {
				t.Errorf("archive cleaned before terminal acknowledgement: %v", err)
			}
			if attempt == 1 {
				return jobStatusResponse(request, http.StatusTooManyRequests, "1")
			}
			return jobStatusResponse(request, http.StatusOK, "")
		})}
		executor.client = apiclient.NewAPIClient(config)
		executor.Execute(t.Context(), upload)
		attempts = uploadReports.snapshot()
		if len(attempts) != 2 {
			t.Fatalf("upload terminal reports = %d, want 2", len(attempts))
		}
		for _, attempt := range attempts {
			if attempt.path != "/jobs/"+upload.Id+"/status" || attempt.body.Status != apiclient.JOBSTATUS_COMPLETED || !bytes.Equal(attempt.raw, attempts[0].raw) {
				t.Errorf("upload retry changed result: %s %s", attempt.path, attempt.raw)
			}
		}
		if _, err := os.Stat(archive); !os.IsNotExist(err) {
			t.Errorf("acknowledged archive remains: %v", err)
		}
		if got := calls.snapshot(); !equalCalls(got, []string{"export:" + testBoxId, "upload:" + artifact.ArcPath}) {
			t.Errorf("checkpoint operation repeated: %v", got)
		}
	})
}
