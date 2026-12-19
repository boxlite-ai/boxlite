// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package executor

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"log/slog"
	"net/http"
	"strings"
	"testing"
	"time"

	apiclient "github.com/boxlite-ai/boxlite/libs/api-client-go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/boxlite-ai/runner/pkg/backend"
	blclient "github.com/boxlite-ai/runner/pkg/boxlite"
)

var errCreateRefused = errors.New("native create refused")

// Backend stub for the CREATE_BOX completion report: Create always succeeds and
// PendingImageReport answers with the configured digest while it is configured
// as still owed, mirroring the boxlite client's owed-report lifecycle.
type reportedImageBackend struct {
	*fakeBackend
	createdBoxID   string
	daemonVersion  string
	createErr      error
	digest         string
	pending        bool
	pendingReadsOf string
}

func (b *reportedImageBackend) Create(context.Context, dto.CreateBoxDTO) (string, string, error) {
	if b.createErr != nil {
		return "", "", b.createErr
	}
	return b.createdBoxID, b.daemonVersion, nil
}

func (b *reportedImageBackend) PendingImageReport(boxId string) (blclient.PulledImage, bool) {
	b.pendingReadsOf = boxId
	if !b.pending || boxId != b.createdBoxID {
		return blclient.PulledImage{}, false
	}
	return blclient.PulledImage{Digest: b.digest, SizeBytes: 1024}, true
}

func newReportedImageExecutor(t *testing.T, backend backend.BoxBackend) *jobStatusReports {
	t.Helper()
	reports := &jobStatusReports{}
	config := apiclient.NewConfiguration()
	config.Servers = apiclient.ServerConfigurations{{URL: "http://runner-report.test"}}
	config.HTTPClient = &http.Client{Transport: jobStatusRoundTripper(func(request *http.Request) (*http.Response, error) {
		reports.record(t, request)
		return jobStatusResponse(request, http.StatusOK, "")
	})}
	executor := &Executor{reportCtx: t.Context(), log: slog.New(slog.NewTextHandler(io.Discard, nil)), client: apiclient.NewAPIClient(config), backend: backend}
	executor.Execute(t.Context(), reportedImageJob())
	return reports
}

func reportedImageJob() *apiclient.Job {
	job := apiclient.NewJob(testJobId, apiclient.JOBTYPE_CREATE_BOX, apiclient.JOBSTATUS_IN_PROGRESS, "BOX", testBoxId, time.Now().Add(-time.Second).Format(time.RFC3339Nano))
	job.SetUpdatedAt(time.Now().Format(time.RFC3339Nano))
	job.SetPayload(`{}`)
	return job
}

func reportedDigestOf(t *testing.T, body apiclient.UpdateJobStatus) (string, bool) {
	t.Helper()
	raw, ok := body.AdditionalProperties["reportedImage"]
	if !ok {
		return "", false
	}
	encoded, err := json.Marshal(raw)
	if err != nil {
		t.Fatalf("reportedImage is not JSON: %v", err)
	}
	var decoded struct {
		Digest string `json:"digest"`
	}
	if err := json.Unmarshal(encoded, &decoded); err != nil {
		t.Fatalf("reportedImage does not decode: %v", err)
	}
	return decoded.Digest, true
}

func TestCreateBoxCompletionReportsResolvedDigest(t *testing.T) {
	digest := "sha256:" + strings.Repeat("ab", 32)
	backend := &reportedImageBackend{fakeBackend: &fakeBackend{calls: &callLog{}}, createdBoxID: testBoxId, daemonVersion: "daemon-v1", digest: digest, pending: true}

	reports := newReportedImageExecutor(t, backend)

	attempts := reports.snapshot()
	if len(attempts) != 1 {
		t.Fatalf("terminal reports = %d, want 1", len(attempts))
	}
	got, ok := reportedDigestOf(t, attempts[0].body)
	if !ok || got != digest {
		t.Fatalf("reportedImage = %q present=%v, want digest %q", got, ok, digest)
	}
	if backend.pendingReadsOf != testBoxId {
		t.Fatalf("PendingImageReport read for box %q, want %q", backend.pendingReadsOf, testBoxId)
	}
	if attempts[0].body.GetResultMetadata() == "" {
		t.Fatal("daemon version metadata vanished from the create report")
	}
}

// A BoxSync tick that delivered the owed report first clears it; the callback
// must then add nothing instead of re-reporting a stale digest.
func TestCreateBoxCompletionOmitsDigestWhenAlreadyDelivered(t *testing.T) {
	backend := &reportedImageBackend{fakeBackend: &fakeBackend{calls: &callLog{}}, createdBoxID: testBoxId, daemonVersion: "daemon-v1", digest: "sha256:" + strings.Repeat("cd", 32), pending: false}

	reports := newReportedImageExecutor(t, backend)

	attempts := reports.snapshot()
	if len(attempts) != 1 {
		t.Fatalf("terminal reports = %d, want 1", len(attempts))
	}
	if _, ok := reportedDigestOf(t, attempts[0].body); ok {
		t.Fatal("reportedImage present on a report whose owed digest was already delivered")
	}
}

func TestCreateBoxFailureReportCarriesNoDigest(t *testing.T) {
	backend := &reportedImageBackend{fakeBackend: &fakeBackend{calls: &callLog{}}, createdBoxID: testBoxId, daemonVersion: "daemon-v1", digest: "sha256:" + strings.Repeat("ef", 32), pending: true, createErr: errCreateRefused}

	reports := newReportedImageExecutor(t, backend)

	attempts := reports.snapshot()
	if len(attempts) != 1 || attempts[0].body.Status != apiclient.JOBSTATUS_FAILED {
		t.Fatalf("want a single FAILED report, got %+v", attempts)
	}
	if _, ok := reportedDigestOf(t, attempts[0].body); ok {
		t.Fatal("failed create carried a digest")
	}
}

// The pending report is only owed by CREATE_BOX: another job type touching the
// same box id must not attach it to its own report.
func TestNonCreateJobReportCarriesNoDigest(t *testing.T) {
	backend := &reportedImageBackend{fakeBackend: &fakeBackend{calls: &callLog{}}, createdBoxID: testBoxId, daemonVersion: "daemon-v1", digest: "sha256:" + strings.Repeat("12", 32), pending: true}

	job := apiclient.NewJob(testJobId, apiclient.JOBTYPE_STOP_BOX, apiclient.JOBSTATUS_IN_PROGRESS, "BOX", testBoxId, time.Now().Add(-time.Second).Format(time.RFC3339Nano))
	job.SetPayload(`{}`)
	config := apiclient.NewConfiguration()
	config.Servers = apiclient.ServerConfigurations{{URL: "http://runner-report.test"}}
	reports := &jobStatusReports{}
	config.HTTPClient = &http.Client{Transport: jobStatusRoundTripper(func(request *http.Request) (*http.Response, error) {
		reports.record(t, request)
		return jobStatusResponse(request, http.StatusOK, "")
	})}
	executor := &Executor{reportCtx: t.Context(), log: slog.New(slog.NewTextHandler(io.Discard, nil)), client: apiclient.NewAPIClient(config), backend: backend}
	executor.Execute(t.Context(), job)

	attempts := reports.snapshot()
	if len(attempts) != 1 {
		t.Fatalf("terminal reports = %d, want 1", len(attempts))
	}
	if _, ok := reportedDigestOf(t, attempts[0].body); ok {
		t.Fatal("non-create job attached a digest to its report")
	}
	if backend.pendingReadsOf != "" {
		t.Fatal("PendingImageReport was consulted for a non-create job")
	}
}

// A backend without the capability (another runtime, an older adapter) simply
// reports nothing: the field is optional on the wire and the tick path keeps
// working as before.
func TestBackendWithoutDigestCapabilityOmitsField(t *testing.T) {
	backend := &jobStatusBackend{fakeBackend: &fakeBackend{calls: &callLog{}}}
	job := apiclient.NewJob(testJobId, apiclient.JOBTYPE_CREATE_BOX, apiclient.JOBSTATUS_IN_PROGRESS, "BOX", testBoxId, time.Now().Format(time.RFC3339Nano))
	config := apiclient.NewConfiguration()
	config.Servers = apiclient.ServerConfigurations{{URL: "http://runner-report.test"}}
	reports := &jobStatusReports{}
	config.HTTPClient = &http.Client{Transport: jobStatusRoundTripper(func(request *http.Request) (*http.Response, error) {
		reports.record(t, request)
		return jobStatusResponse(request, http.StatusOK, "")
	})}
	executor := &Executor{reportCtx: t.Context(), log: slog.New(slog.NewTextHandler(io.Discard, nil)), client: apiclient.NewAPIClient(config), backend: backend}

	if err := executor.updateJobStatus(t.Context(), job, apiclient.JOBSTATUS_COMPLETED, nil, nil); err != nil {
		t.Fatalf("report failed: %v", err)
	}
	attempts := reports.snapshot()
	if len(attempts) != 1 {
		t.Fatalf("terminal reports = %d, want 1", len(attempts))
	}
	if _, ok := reportedDigestOf(t, attempts[0].body); ok {
		t.Fatal("backend without capability attached a digest")
	}
}

// An owed report with an empty digest carries nothing: the digest field must
// never go out empty, which the control plane would refuse as a non-sha256.
func TestCreateBoxCompletionOmitsEmptyDigest(t *testing.T) {
	backend := &reportedImageBackend{fakeBackend: &fakeBackend{calls: &callLog{}}, createdBoxID: testBoxId, daemonVersion: "daemon-v1", digest: "", pending: true}

	reports := newReportedImageExecutor(t, backend)

	attempts := reports.snapshot()
	if len(attempts) != 1 {
		t.Fatalf("terminal reports = %d, want 1", len(attempts))
	}
	if _, ok := reportedDigestOf(t, attempts[0].body); ok {
		t.Fatal("empty digest was attached to the report")
	}
}

// A report retry (429 then success) must carry the same digest on every
// attempt: a lost digest on the winning attempt would silently drop the pin
// for boxes whose tick channel never fires.
func TestCreateBoxCompletionDigestSurvivesReportRetry(t *testing.T) {
	digest := "sha256:" + strings.Repeat("34", 32)
	backend := &reportedImageBackend{fakeBackend: &fakeBackend{calls: &callLog{}}, createdBoxID: testBoxId, daemonVersion: "daemon-v1", digest: digest, pending: true}

	reports := &jobStatusReports{}
	config := apiclient.NewConfiguration()
	config.Servers = apiclient.ServerConfigurations{{URL: "http://runner-report.test"}}
	config.HTTPClient = &http.Client{Transport: jobStatusRoundTripper(func(request *http.Request) (*http.Response, error) {
		attempt := reports.record(t, request)
		if attempt == 1 {
			return jobStatusResponse(request, http.StatusTooManyRequests, "")
		}
		return jobStatusResponse(request, http.StatusOK, "")
	})}
	executor := &Executor{reportCtx: t.Context(), log: slog.New(slog.NewTextHandler(io.Discard, nil)), client: apiclient.NewAPIClient(config), backend: backend}
	executor.Execute(t.Context(), reportedImageJob())

	attempts := reports.snapshot()
	if len(attempts) != 2 {
		t.Fatalf("terminal reports = %d, want 2 (one 429, one success)", len(attempts))
	}
	for i, attempt := range attempts {
		got, ok := reportedDigestOf(t, attempt.body)
		if !ok || got != digest {
			t.Fatalf("attempt %d: reportedImage = %q present=%v, want %q", i+1, got, ok, digest)
		}
	}
}
