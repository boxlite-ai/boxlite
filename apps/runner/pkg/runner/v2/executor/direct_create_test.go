// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package executor

import (
	"context"
	"encoding/json"
	"errors"
	"log/slog"
	"net/http"
	"strconv"
	"sync"
	"sync/atomic"
	"testing"
	"testing/synctest"
	"time"

	apiclient "github.com/boxlite-ai/boxlite/libs/api-client-go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
)

type directCreateBackend struct {
	*fakeBackend
	calls      atomic.Int32
	started    chan struct{}
	release    chan struct{}
	contextErr chan error
	startOnce  sync.Once
}

func (b *directCreateBackend) Create(ctx context.Context, _ dto.CreateBoxDTO) (string, string, error) {
	b.calls.Add(1)
	if b.started != nil {
		b.startOnce.Do(func() { close(b.started) })
	}
	if b.release != nil {
		<-b.release
	}
	if b.contextErr != nil {
		b.contextErr <- ctx.Err()
	}
	return "box-1", "direct-daemon", nil
}

type directCreateAccepter interface {
	AcceptDirectCreate(context.Context, *apiclient.Job) error
}

func acceptDirectCreate(executor *Executor, ctx context.Context, job *apiclient.Job) error {
	accepter, ok := any(executor).(directCreateAccepter)
	if !ok {
		return errors.New("direct create acceptance is unavailable")
	}
	return accepter.AcceptDirectCreate(ctx, job)
}

func directCreateJob() *apiclient.Job {
	job := apiclient.NewJob(testJobId, apiclient.JOBTYPE_CREATE_BOX, apiclient.JOBSTATUS_IN_PROGRESS, "BOX", testBoxId, time.Now().Format(time.RFC3339Nano))
	job.SetPayload(`{"id":"box-1","image":"alpine"}`)
	return job
}

func waitDirectReports(t *testing.T, h *harness, count int) []reportedStatus {
	t.Helper()
	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		h.mu.Lock()
		if len(h.reported) == count {
			reports := append([]reportedStatus(nil), h.reported...)
			h.mu.Unlock()
			return reports
		}
		h.mu.Unlock()
		time.Sleep(5 * time.Millisecond)
	}
	h.mu.Lock()
	defer h.mu.Unlock()
	t.Fatalf("callback count = %d, want %d", len(h.reported), count)
	return nil
}

func setDirectReportStatus(h *harness, status int) {
	h.mu.Lock()
	h.reportStatus = status
	h.mu.Unlock()
}

// assertNoDirectReports asserts that nothing beyond `count` callbacks arrives
// within a short window: a settled or refused entry must send nothing further,
// and a fixed sleep only proved that absence for exactly as long as it waited.
// Mirrors waitDirectReports' polling shape with the polarity flipped.
func assertNoDirectReports(t *testing.T, h *harness, count int) {
	t.Helper()
	deadline := time.Now().Add(200 * time.Millisecond)
	for time.Now().Before(deadline) {
		h.mu.Lock()
		grew := len(h.reported) > count
		h.mu.Unlock()
		if grew {
			t.Fatalf("callbacks grew past %d within the window: %d", count, len(h.reported))
		}
		time.Sleep(5 * time.Millisecond)
	}
}

// waitForDirectReportClaimRelease waits until the entry's in-flight report
// attempt has released its claim: a duplicate accept that lands earlier
// correctly loses beginReport and sends nothing, so the retry a duplicate is
// supposed to spawn only exists once the previous attempt has settled.
func waitForDirectReportClaimRelease(t *testing.T, cache *jobCache, entry *jobCacheEntry) {
	t.Helper()
	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		cache.mu.Lock()
		released := !entry.reporting
		cache.mu.Unlock()
		if released {
			return
		}
		time.Sleep(5 * time.Millisecond)
	}
	t.Fatal("the in-flight report never released its claim")
}

func TestDirectCreateAcceptsBeforeCreateAndDetachesRequestCancellation(t *testing.T) {
	h := newHarness(t, nil)
	backend := &directCreateBackend{
		fakeBackend: h.backend,
		started:     make(chan struct{}),
		release:     make(chan struct{}),
		contextErr:  make(chan error, 1),
	}
	h.executor.backend = backend
	ctx, cancel := context.WithCancel(context.Background())

	if err := acceptDirectCreate(h.executor, ctx, directCreateJob()); err != nil {
		t.Fatal(err)
	}
	select {
	case <-backend.started:
	case <-time.After(time.Second):
		t.Fatal("CREATE_BOX did not start in the background")
	}
	cancel()
	close(backend.release)
	if err := <-backend.contextErr; err != nil {
		t.Fatalf("accepted create inherited request cancellation: %v", err)
	}
	reports := waitDirectReports(t, h, 1)
	assertCompleted(t, reports[0])
	if reports[0].body.GetResultMetadata() != `{"daemonVersion":"direct-daemon"}` {
		t.Fatalf("result metadata = %q", reports[0].body.GetResultMetadata())
	}
}

func TestDirectCreateConcurrentRetriesExecuteOnce(t *testing.T) {
	h := newHarness(t, nil)
	backend := &directCreateBackend{fakeBackend: h.backend, started: make(chan struct{}), release: make(chan struct{})}
	h.executor.backend = backend
	job := directCreateJob()

	const callers = 16
	errorsCh := make(chan error, callers)
	var callersReady sync.WaitGroup
	callersReady.Add(callers)
	for range callers {
		go func() {
			callersReady.Done()
			errorsCh <- acceptDirectCreate(h.executor, context.Background(), job)
		}()
	}
	callersReady.Wait()
	for range callers {
		if err := <-errorsCh; err != nil {
			t.Fatal(err)
		}
	}
	select {
	case <-backend.started:
	case <-time.After(time.Second):
		t.Fatal("CREATE_BOX did not start")
	}
	if got := backend.calls.Load(); got != 1 {
		t.Fatalf("native Create calls while blocked = %d, want 1", got)
	}
	close(backend.release)
	waitDirectReports(t, h, 1)

	if err := acceptDirectCreate(h.executor, context.Background(), job); err != nil {
		t.Fatal(err)
	}
	assertNoDirectReports(t, h, 1)
	if got := backend.calls.Load(); got != 1 {
		t.Fatalf("native Create calls after confirmed completion = %d, want 1", got)
	}
}

func TestDirectCreateRetriesOnlyAnUnconfirmedCompletionCallback(t *testing.T) {
	h := newHarness(t, nil)
	backend := &directCreateBackend{fakeBackend: h.backend}
	h.executor.backend = backend
	job := directCreateJob()
	setDirectReportStatus(h, http.StatusBadRequest)

	if err := acceptDirectCreate(h.executor, context.Background(), job); err != nil {
		t.Fatal(err)
	}
	first := waitDirectReports(t, h, 1)[0]
	// The failed attempt releases its claim when the 400 lands client-side, and
	// a duplicate accept racing that release correctly sends nothing. Wait for
	// the release so the accept below deterministically owns the retry.
	entry, _, err := h.executor.directJobCache().register(testJobId)
	if err != nil {
		t.Fatal(err)
	}
	waitForDirectReportClaimRelease(t, h.executor.directJobCache(), entry)
	setDirectReportStatus(h, http.StatusOK)
	if err := acceptDirectCreate(h.executor, context.Background(), job); err != nil {
		t.Fatal(err)
	}
	second := waitDirectReports(t, h, 2)[1]
	if got := backend.calls.Load(); got != 1 {
		t.Fatalf("native Create calls after callback retry = %d, want 1", got)
	}
	if second.body.Status != first.body.Status || second.body.GetResultMetadata() != first.body.GetResultMetadata() {
		t.Fatalf("callback result changed: first=%#v second=%#v", first.body, second.body)
	}

	if err := acceptDirectCreate(h.executor, context.Background(), job); err != nil {
		t.Fatal(err)
	}
	assertNoDirectReports(t, h, 2)
}

func TestDirectCreateCacheCapacityFromExecutorConfig(t *testing.T) {
	t.Setenv("BOXLITE_API_URL", "http://127.0.0.1")
	t.Setenv("BOXLITE_RUNNER_TOKEN", "test-runner-token")
	for _, tc := range []struct{ configured, want int }{{0, 2048}, {1024, 1024}} {
		e, err := NewExecutor(t.Context(), &ExecutorConfig{Logger: slog.Default(), DirectCreateJobCacheCapacity: tc.configured})
		if err != nil {
			t.Fatal(err)
		}
		cache := e.directJobCache()
		for i := range tc.want {
			if _, _, err := cache.register(strconv.Itoa(i)); err != nil {
				t.Fatalf("job %d of %d: %v", i+1, tc.want, err)
			}
		}
		if _, _, err := cache.register("overflow"); !errors.Is(err, ErrDirectCreateCapacity) {
			t.Fatalf("capacity %d: overflow returned %v", tc.want, err)
		}
	}
}

func TestDirectCreateCacheBoundsCapacityWithoutExpiringRunningJobs(t *testing.T) {
	if defaultJobCacheTTL != 300*time.Second {
		t.Fatalf("default job cache TTL = %v, want 300s", defaultJobCacheTTL)
	}
	now := time.Now()
	cache := newJobCache(time.Minute, 1, func() time.Time { return now })
	first, isNew, err := cache.register("job-1")
	if err != nil || !isNew {
		t.Fatalf("first registration = new=%t, err=%v", isNew, err)
	}
	now = now.Add(2 * time.Minute)
	duplicate, isNew, err := cache.register("job-1")
	if err != nil || isNew || duplicate != first {
		t.Fatalf("running duplicate expired: new=%t, err=%v", isNew, err)
	}
	if _, _, err := cache.register("job-2"); !errors.Is(err, ErrDirectCreateCapacity) {
		t.Fatalf("registration above running capacity = %v, want capacity error", err)
	}

	cache.complete(first, &jobResult{status: apiclient.JOBSTATUS_COMPLETED})
	now = now.Add(30 * time.Second)
	if _, isNew, err := cache.register("job-1"); err != nil || isNew {
		t.Fatalf("completed entry expired before its TTL: new=%t, err=%v", isNew, err)
	}
	cache.markReported(first)
	now = now.Add(31 * time.Second)
	second, isNew, err := cache.register("job-2")
	if err != nil || !isNew {
		t.Fatalf("registration after TTL = new=%t, err=%v", isNew, err)
	}
	if second == first || len(cache.entries) != 1 {
		t.Fatalf("expired entry was not evicted within capacity: %#v", cache.entries)
	}
}

func TestDirectCreateRejectsNewWorkWhileEveryCacheSlotIsRunning(t *testing.T) {
	h := newHarness(t, nil)
	backend := &directCreateBackend{fakeBackend: h.backend, release: make(chan struct{})}
	h.executor.backend = backend
	h.executor.jobcache = newJobCache(time.Minute, 1, time.Now)
	first := directCreateJob()
	if err := acceptDirectCreate(h.executor, context.Background(), first); err != nil {
		t.Fatal(err)
	}

	second := directCreateJob()
	second.SetId("job-2")
	if err := acceptDirectCreate(h.executor, context.Background(), second); !errors.Is(err, ErrDirectCreateCapacity) {
		t.Fatalf("dispatch above running capacity = %v, want capacity error", err)
	}

	// Completing the running job leaves a done entry, which the next dispatch evicts.
	close(backend.release)
	waitDirectReports(t, h, 1)
	if err := acceptDirectCreate(h.executor, context.Background(), second); err != nil {
		t.Fatalf("dispatch after a slot completed = %v", err)
	}
	waitDirectReports(t, h, 2)
}

func TestDirectCreateKeepsRetryingACallbackTheAPIDidNotConfirm(t *testing.T) {
	h := newHarness(t, nil)
	h.executor.backend = &directCreateBackend{fakeBackend: h.backend}
	job := directCreateJob()
	setDirectReportStatus(h, http.StatusBadRequest)

	// The first callback is refused, so the completion stays unconfirmed.
	if err := acceptDirectCreate(h.executor, context.Background(), job); err != nil {
		t.Fatal(err)
	}
	waitDirectReports(t, h, 1)
	entry, _, err := h.executor.directJobCache().register(testJobId)
	if err != nil {
		t.Fatal(err)
	}

	// Each repeat dispatch retries only the saved callback, never native
	// Create. Each repeat waits for the previous attempt to release its claim:
	// a dispatch racing an in-flight attempt correctly sends nothing.
	for want := 2; want <= 3; want++ {
		waitForDirectReportClaimRelease(t, h.executor.directJobCache(), entry)
		if err := acceptDirectCreate(h.executor, context.Background(), job); err != nil {
			t.Fatal(err)
		}
		waitDirectReports(t, h, want)
	}
	h.mu.Lock()
	defer h.mu.Unlock()
	for _, report := range h.reported {
		if report.body.GetStatus() != apiclient.JOBSTATUS_COMPLETED {
			t.Fatalf("retried callback changed status: %#v", report.body)
		}
	}
}

func TestDirectCreateRefusesNewWorkOnceShutdownHasBegun(t *testing.T) {
	h := newHarness(t, nil)
	backend := &directCreateBackend{fakeBackend: h.backend}
	h.executor.backend = backend
	h.stopReporting()

	if err := acceptDirectCreate(h.executor, context.Background(), directCreateJob()); !errors.Is(err, ErrDirectCreateShuttingDown) {
		t.Fatalf("dispatch after shutdown began = %v, want shutdown error", err)
	}
	assertNoDirectReports(t, h, 0)
	if got := backend.calls.Load(); got != 0 {
		t.Fatalf("native Create ran after shutdown began: %d", got)
	}
}

func TestDirectCreateStartupReplaySkipsAJobTheIntakeAccepted(t *testing.T) {
	h := newHarness(t, nil)
	backend := &directCreateBackend{fakeBackend: h.backend, started: make(chan struct{}), release: make(chan struct{})}
	h.executor.backend = backend
	job := directCreateJob()

	// The intake accepts the job before the startup replay lists it.
	if err := acceptDirectCreate(h.executor, context.Background(), job); err != nil {
		t.Fatal(err)
	}
	select {
	case <-backend.started:
	case <-time.After(time.Second):
		t.Fatal("CREATE_BOX did not start")
	}

	// The replay shares the dedupe cache: a job the intake accepted must not
	// run a second native Create or re-report while it is still running.
	h.executor.Recover(context.Background(), job)
	close(backend.release)
	waitDirectReports(t, h, 1)
	assertNoDirectReports(t, h, 1)

	if got := backend.calls.Load(); got != 1 {
		t.Fatalf("native Create calls after replay = %d, want 1", got)
	}
}

func TestDirectCreateIntakeSkipsAJobTheStartupReplayRegistered(t *testing.T) {
	h := newHarness(t, nil)
	backend := &directCreateBackend{fakeBackend: h.backend, started: make(chan struct{}), release: make(chan struct{})}
	h.executor.backend = backend
	job := directCreateJob()

	// The replay registers the job first (it was listed as IN_PROGRESS at
	// startup), and a duplicate dispatch must not execute it again.
	h.executor.Recover(context.Background(), job)
	select {
	case <-backend.started:
	case <-time.After(time.Second):
		t.Fatal("CREATE_BOX did not start from the replay")
	}

	if err := acceptDirectCreate(h.executor, context.Background(), job); err != nil {
		t.Fatal(err)
	}
	close(backend.release)
	waitDirectReports(t, h, 1)
	assertNoDirectReports(t, h, 1)

	if got := backend.calls.Load(); got != 1 {
		t.Fatalf("native Create calls after duplicate dispatch = %d, want 1", got)
	}
}

func captureReplayReports(reports *[]apiclient.UpdateJobStatus) *apiclient.APIClient {
	cfg := apiclient.NewConfiguration()
	cfg.Servers[0].URL = "http://runner.test"
	cfg.HTTPClient = &http.Client{Transport: secretRoundTrip(func(req *http.Request) (*http.Response, error) {
		var report apiclient.UpdateJobStatus
		if err := json.NewDecoder(req.Body).Decode(&report); err != nil {
			return nil, err
		}
		*reports = append(*reports, report)
		return &http.Response{StatusCode: http.StatusNoContent, Body: http.NoBody}, nil
	})}
	return apiclient.NewAPIClient(cfg)
}

func TestStartupReplayWithFullCacheDoesNotRefetchCredentials(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		backend := &secretBackend{}
		e := secretExecutor(backend, nil)
		e.jobcache = newJobCache(time.Minute, 1, time.Now)
		busy, _, err := e.jobcache.register("busy")
		if err != nil {
			t.Fatal(err)
		}
		var reports []apiclient.UpdateJobStatus
		e.client = captureReplayReports(&reports)
		job := secretJob(t, true, requestedSecrets())
		e.Recover(t.Context(), job)
		synctest.Wait()
		if len(reports) != 1 || reports[0].Status != apiclient.JOBSTATUS_FAILED || reports[0].GetErrorMessage() != "secret fetch may have been attempted before runner restart. Please submit a new create request" {
			t.Fatalf("startup replay reports: %+v", reports)
		}
		if len(backend.created) != 0 || job.Payload != nil || e.jobcache.entries["busy"] != busy {
			t.Fatal("replay created a box, retained credentials or displaced in-flight work")
		}
	})
}

func TestStartupReplayReportsCachedResultWithoutCreatingAgain(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		backend := &secretBackend{}
		e := secretExecutor(backend, nil)
		var reports []apiclient.UpdateJobStatus
		e.client = captureReplayReports(&reports)
		entry, _ := completedEntry(t, &harness{executor: e})
		job := directCreateJob()
		e.Recover(t.Context(), job)
		synctest.Wait()
		if len(reports) != 1 || reports[0].Status != apiclient.JOBSTATUS_COMPLETED || !entry.reported {
			t.Fatalf("cached replay reports: %+v", reports)
		}
		if job.Payload != nil || len(backend.created) != 0 {
			t.Fatal("cached replay retained the payload or ran create again")
		}
	})
}

func TestPrimaryReportYieldsToExistingClaim(t *testing.T) {
	h := newHarness(t, nil)
	entry, _ := completedEntry(t, h)
	cache := h.executor.directJobCache()
	if !cache.beginReport(entry) {
		t.Fatal("could not claim report")
	}
	h.executor.backend = &directCreateBackend{fakeBackend: h.backend}
	h.executor.execute(t.Context(), directCreateJob(), entry)
	if len(h.reported) != 0 || !entry.reporting || entry.reported {
		t.Fatal("primary report interfered with an existing claim")
	}
}

// --- retryDirectReport -------------------------------------------------------

func completedEntry(t *testing.T, h *harness) (*jobCacheEntry, *jobResult) {
	t.Helper()
	entry, _, err := h.executor.directJobCache().register(testJobId)
	if err != nil {
		t.Fatal(err)
	}
	result := &jobResult{
		status:         apiclient.JOBSTATUS_COMPLETED,
		resultMetadata: `{"daemonVersion":"direct-daemon"}`,
	}
	h.executor.directJobCache().complete(entry, result)
	return entry, result
}

// A duplicate accept racing a startup replay hands the same finished entry to
// retryDirectReport; the reporting flag must arbitrate exactly one report
// attempt for that result.
func TestDirectReportRetryRunsExactlyOncePerEntry(t *testing.T) {
	h := newHarness(t, nil)
	entry, result := completedEntry(t, h)
	job := directCreateJob()

	var wg sync.WaitGroup
	for i := 0; i < 5; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			h.executor.retryDirectReport(context.Background(), job, entry, result)
		}()
	}
	wg.Wait()

	reports := waitDirectReports(t, h, 1)
	assertCompleted(t, reports[0])

	// A settled entry reports nothing further, whatever replays arrive.
	h.executor.retryDirectReport(context.Background(), job, entry, result)
	assertNoDirectReports(t, h, 1)
}

// A failed report releases the reporting claim: the next replay must be able
// to retry the report instead of finding it claimed forever.
func TestDirectReportRetryFailureReleasesTheClaim(t *testing.T) {
	h := newHarness(t, nil)
	entry, result := completedEntry(t, h)
	job := directCreateJob()

	// 400 is non-retryable, so each attempt is exactly one callback.
	setDirectReportStatus(h, http.StatusBadRequest)
	h.executor.retryDirectReport(context.Background(), job, entry, result)
	h.executor.retryDirectReport(context.Background(), job, entry, result)
	h.mu.Lock()
	attempts := len(h.reported)
	h.mu.Unlock()
	if attempts != 2 {
		t.Fatalf("report attempts across a failed retry = %d, want 2", attempts)
	}

	// A succeeding attempt settles the entry and closes the window.
	setDirectReportStatus(h, http.StatusOK)
	h.executor.retryDirectReport(context.Background(), job, entry, result)
	reports := waitDirectReports(t, h, 3)
	assertCompleted(t, reports[2])
	h.executor.retryDirectReport(context.Background(), job, entry, result)
	assertNoDirectReports(t, h, 3)
}

// The retry reports on the executor's context, not the caller's: an HTTP
// request that already returned (or a startup sequence that moved on) must
// not own the report's lifetime.
func TestDirectReportRetrySurvivesCallerCancellation(t *testing.T) {
	h := newHarness(t, nil)
	entry, result := completedEntry(t, h)
	job := directCreateJob()

	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	h.executor.retryDirectReport(ctx, job, entry, result)

	reports := waitDirectReports(t, h, 1)
	assertCompleted(t, reports[0])
}

// The retry only reports the cached result: re-accepting a finished job must
// drop the payload before spawning the retry instead of keeping its memory
// alive for the report's lifetime.
func TestDirectReportRetryDropsTheJobPayload(t *testing.T) {
	h := newHarness(t, nil)
	_, _ = completedEntry(t, h)
	job := directCreateJob()

	if err := acceptDirectCreate(h.executor, context.Background(), job); err != nil {
		t.Fatal(err)
	}

	if payload := job.GetPayload(); payload != "" {
		t.Fatalf("payload after a finished job was re-accepted = %q, want empty", payload)
	}
	reports := waitDirectReports(t, h, 1)
	assertCompleted(t, reports[0])
}

// The primary report claims the entry's reporting loop at its first
// updateJobStatus: a duplicate accept that arrives while that report is in
// flight must lose the claim and send nothing, instead of racing the primary
// with an overlapping report attempt.
func TestDirectCreateDuplicateAcceptCannotReportWhileThePrimaryReports(t *testing.T) {
	h := newHarness(t, nil)
	backend := &directCreateBackend{fakeBackend: h.backend}
	h.executor.backend = backend
	job := directCreateJob()

	firstReportArrived := make(chan struct{})
	release := make(chan struct{})
	var holdOnce sync.Once
	h.reportHook = func() {
		holdOnce.Do(func() {
			close(firstReportArrived)
			<-release
		})
	}

	if err := acceptDirectCreate(h.executor, context.Background(), job); err != nil {
		t.Fatal(err)
	}
	<-firstReportArrived

	if err := acceptDirectCreate(h.executor, context.Background(), job); err != nil {
		t.Fatal(err)
	}
	// The duplicate lost the claim: it must send nothing while the primary's
	// report is still held in flight. The primary's callback is already
	// recorded here — the harness appends before the hook runs — so the
	// window must show no growth beyond it.
	assertNoDirectReports(t, h, 1)

	close(release)
	reports := waitDirectReports(t, h, 1)
	assertCompleted(t, reports[0])

	// The settled entry reports nothing further, whatever replays arrive.
	if err := acceptDirectCreate(h.executor, context.Background(), job); err != nil {
		t.Fatal(err)
	}
	assertNoDirectReports(t, h, 1)
}

// The TTL sweep must not drop an entry whose report is still in flight: its
// cached result is the only copy, and losing it would let a duplicate accept
// re-execute a job that is mid-report.
func TestDirectCreateCacheEvictionKeepsReportingEntries(t *testing.T) {
	now := time.Now()
	cache := newJobCache(time.Minute, 2, func() time.Time { return now })
	reporting, _, err := cache.register("job-1")
	if err != nil {
		t.Fatal(err)
	}
	settled, _, err := cache.register("job-2")
	if err != nil {
		t.Fatal(err)
	}
	result := &jobResult{status: apiclient.JOBSTATUS_COMPLETED}
	cache.complete(reporting, result)
	now = now.Add(30 * time.Second)
	cache.complete(settled, result)
	if !cache.beginReport(reporting) {
		t.Fatal("the primary report could not claim the entry")
	}

	// Both entries are past their TTL: the sweep keeps the reporting entry
	// and drops only the settled one.
	now = now.Add(10 * time.Minute)
	if _, isNew, err := cache.register("job-3"); err != nil || !isNew {
		t.Fatalf("registration after the sweep = new=%t, err=%v", isNew, err)
	}
	if current, isNew, err := cache.register("job-1"); err != nil || isNew || current != reporting {
		t.Fatalf("reporting entry was evicted: new=%t, err=%v, entry=%v", isNew, err, current == reporting)
	}
	done, cached, reported := cache.snapshot(reporting)
	if !done || cached == nil || cached.status != apiclient.JOBSTATUS_COMPLETED || reported {
		t.Fatalf("reporting entry lost its cached result: done=%t result=%#v reported=%t", done, cached, reported)
	}
	if len(cache.entries) != 2 {
		t.Fatalf("entries after the sweep = %d, want the reporting entry plus the new one", len(cache.entries))
	}
}

// Capacity eviction must skip reporting entries too: the reporting entry's
// expiry is the older one, so the evictor picks the settled entry instead.
func TestDirectCreateCacheCapacityEvictionSkipsReportingEntries(t *testing.T) {
	now := time.Now()
	cache := newJobCache(time.Minute, 2, func() time.Time { return now })
	reporting, _, err := cache.register("job-1")
	if err != nil {
		t.Fatal(err)
	}
	settled, _, err := cache.register("job-2")
	if err != nil {
		t.Fatal(err)
	}
	result := &jobResult{status: apiclient.JOBSTATUS_COMPLETED}
	cache.complete(reporting, result)
	now = now.Add(30 * time.Second)
	cache.complete(settled, result)
	// The evictable candidate must be genuinely settled: reported, not merely
	// finished. An unreported result stays protected.
	cache.markReported(settled)
	if !cache.beginReport(reporting) {
		t.Fatal("the primary report could not claim the entry")
	}

	if _, isNew, err := cache.register("job-3"); err != nil || !isNew {
		t.Fatalf("registration under capacity pressure = new=%t, err=%v", isNew, err)
	}
	if current, isNew, err := cache.register("job-1"); err != nil || isNew || current != reporting {
		t.Fatalf("reporting entry was capacity-evicted: new=%t, err=%v, entry=%v", isNew, err, current == reporting)
	}
	if len(cache.entries) != 2 {
		t.Fatalf("entries after the eviction = %d, want the reporting entry plus the new one", len(cache.entries))
	}
}

// Capacity eviction must also skip a done-but-unreported entry: its result is
// the only copy of a report the API never confirmed, and dropping it strands
// the job unreported. The settled entry is the one spent instead.
func TestDirectCreateCacheCapacityEvictionKeepsUnreportedEntries(t *testing.T) {
	now := time.Now()
	cache := newJobCache(time.Minute, 2, func() time.Time { return now })
	unreported, _, err := cache.register("job-1")
	if err != nil {
		t.Fatal(err)
	}
	settled, _, err := cache.register("job-2")
	if err != nil {
		t.Fatal(err)
	}
	result := &jobResult{status: apiclient.JOBSTATUS_COMPLETED}
	cache.complete(unreported, result)
	now = now.Add(30 * time.Second)
	cache.complete(settled, result)
	cache.markReported(settled)
	// job-1's report failed and released its claim: done, unreported, and the
	// only copy of that result.
	if !cache.beginReport(unreported) {
		t.Fatal("the failed report could not claim the entry")
	}
	cache.abandonReport(unreported)

	if _, isNew, err := cache.register("job-3"); err != nil || !isNew {
		t.Fatalf("registration under capacity pressure = new=%t, err=%v", isNew, err)
	}
	if current, isNew, err := cache.register("job-1"); err != nil || isNew || current != unreported {
		t.Fatalf("unreported entry was capacity-evicted: new=%t, err=%v", isNew, err)
	}
	if cache.entries["job-2"] != nil {
		t.Fatalf("settled entry was not the one evicted: %#v", cache.entries)
	}
	if len(cache.entries) != 2 {
		t.Fatalf("entries after the eviction = %d, want the unreported entry plus the new one", len(cache.entries))
	}
}

// When report delivery keeps failing, every slot can hold a done-but-unreported
// entry none of which capacity may spend: register answers
// ErrDirectCreateCapacity instead of dropping a report it still owes.
func TestDirectCreateCacheRejectsWorkWhenEverySlotIsUnreported(t *testing.T) {
	now := time.Now()
	cache := newJobCache(time.Minute, 2, func() time.Time { return now })
	failed, _, err := cache.register("job-1")
	if err != nil {
		t.Fatal(err)
	}
	owed, _, err := cache.register("job-2")
	if err != nil {
		t.Fatal(err)
	}
	result := &jobResult{status: apiclient.JOBSTATUS_COMPLETED}
	cache.complete(failed, result)
	now = now.Add(30 * time.Second)
	cache.complete(owed, result)
	if !cache.beginReport(failed) {
		t.Fatal("the failed report could not claim the entry")
	}
	cache.abandonReport(failed)

	if _, _, err := cache.register("job-3"); !errors.Is(err, ErrDirectCreateCapacity) {
		t.Fatalf("registration above all-unreported capacity = %v, want capacity error", err)
	}
	if current, isNew, err := cache.register("job-1"); err != nil || isNew || current != failed {
		t.Fatalf("unreported entry was capacity-evicted under pressure: new=%t, err=%v", isNew, err)
	}
}

// The unreported entries capacity may not spend are not stuck forever: once
// past their TTL the sweep reclaims them, so the fallback error clears on its
// own within the cache TTL.
func TestDirectCreateCacheSweepReclaimsAnAbandonedUnreportedEntry(t *testing.T) {
	now := time.Now()
	cache := newJobCache(time.Minute, 1, func() time.Time { return now })
	abandoned, _, err := cache.register("job-1")
	if err != nil {
		t.Fatal(err)
	}
	cache.complete(abandoned, &jobResult{status: apiclient.JOBSTATUS_COMPLETED})
	if !cache.beginReport(abandoned) {
		t.Fatal("the failed report could not claim the entry")
	}
	cache.abandonReport(abandoned)

	now = now.Add(2 * time.Minute)
	if _, isNew, err := cache.register("job-2"); err != nil || !isNew {
		t.Fatalf("registration after the abandoned entry expired = new=%t, err=%v", isNew, err)
	}
	if len(cache.entries) != 1 {
		t.Fatalf("entries after the sweep = %d, want only the new one", len(cache.entries))
	}
}
