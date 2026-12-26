// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package healthcheck

import (
	"context"
	"errors"
	"log/slog"
	"net/http"
	"sync"
	"testing"

	api "github.com/boxlite-ai/boxlite/libs/api-client-go"
)

// The curated-image handback rides the healthcheck response body and is the
// trigger for startup image prewarm. Its handling contract is pinned here
// against handleHealthcheckOutcome directly, with no runtime: the send-path
// suite that exercises the same code through a real request skips on
// virtualization-less CI runners, which would leave the handback uncovered.
// The branches: cache a non-empty list, keep the previous one when the answer
// carries nothing (older control plane, missing field, malformed body), let a
// later answer override, hand out copies rather than the cached slice, fail a
// non-2xx answer, and tolerate a 2xx decode failure instead of failing the
// tick.
type captureHandler struct {
	mu      sync.Mutex
	records []slog.Record
}

func (h *captureHandler) Enabled(context.Context, slog.Level) bool { return true }

func (h *captureHandler) Handle(_ context.Context, r slog.Record) error {
	h.mu.Lock()
	defer h.mu.Unlock()
	h.records = append(h.records, r.Clone())
	return nil
}

func (h *captureHandler) WithAttrs([]slog.Attr) slog.Handler { return h }
func (h *captureHandler) WithGroup(string) slog.Handler      { return h }

func (h *captureHandler) count(message string) int {
	h.mu.Lock()
	defer h.mu.Unlock()
	n := 0
	for _, r := range h.records {
		if r.Message == message {
			n++
		}
	}
	return n
}

func newLearningService(log *slog.Logger) *Service {
	return &Service{log: log}
}

func refsPayload(refs ...string) *api.RunnerHealthcheckResponse {
	p := &api.RunnerHealthcheckResponse{}
	p.SetCuratedImageRefs(refs)
	return p
}

func okResponse() *http.Response {
	return &http.Response{StatusCode: http.StatusOK}
}

func TestHandleHealthcheckOutcomeCuratedRefs(t *testing.T) {
	seed := func(s *Service, refs ...string) {
		if err := s.handleHealthcheckOutcome(context.Background(), refsPayload(refs...), okResponse(), nil); err != nil {
			t.Fatal(err)
		}
	}

	t.Run("hands out nil before any answer arrived", func(t *testing.T) {
		s := newLearningService(slog.New(slog.DiscardHandler))

		if got := s.CuratedImageRefs(); got != nil {
			t.Fatalf("CuratedImageRefs = %v before the first answer, want nil", got)
		}
	})

	t.Run("caches a non-empty list", func(t *testing.T) {
		s := newLearningService(slog.New(slog.DiscardHandler))

		seed(s, "a", "b")

		if got := s.CuratedImageRefs(); len(got) != 2 || got[0] != "a" || got[1] != "b" {
			t.Fatalf("CuratedImageRefs = %v, want [a b]", got)
		}
	})

	t.Run("keeps the previous list when the answer has no curated field", func(t *testing.T) {
		s := newLearningService(slog.New(slog.DiscardHandler))
		seed(s, "kept")

		if err := s.handleHealthcheckOutcome(context.Background(), &api.RunnerHealthcheckResponse{}, okResponse(), nil); err != nil {
			t.Fatal(err)
		}
		if got := s.CuratedImageRefs(); len(got) != 1 || got[0] != "kept" {
			t.Fatalf("CuratedImageRefs = %v, want [kept]", got)
		}
	})

	// A control plane predating the handback answers with an empty body: the
	// generated client decodes that to no payload and no error, so the payload
	// guard keeps the previous list instead of failing the tick.
	t.Run("keeps the previous list when an older control plane answers empty", func(t *testing.T) {
		s := newLearningService(slog.New(slog.DiscardHandler))
		seed(s, "kept")

		if err := s.handleHealthcheckOutcome(context.Background(), nil, okResponse(), nil); err != nil {
			t.Fatal(err)
		}
		if got := s.CuratedImageRefs(); len(got) != 1 || got[0] != "kept" {
			t.Fatalf("CuratedImageRefs = %v, want [kept]", got)
		}
	})

	// A 2xx answer whose body does not decode (a malformed body, or a gateway
	// error page) is tolerated as success without refs.
	t.Run("tolerates a 2xx answer that fails to decode", func(t *testing.T) {
		s := newLearningService(slog.New(slog.DiscardHandler))
		seed(s, "kept")

		err := s.handleHealthcheckOutcome(context.Background(), nil, okResponse(), errors.New("cannot decode body"))
		if err != nil {
			t.Fatalf("a 2xx decode failure must be tolerated: %v", err)
		}
		if got := s.CuratedImageRefs(); len(got) != 1 || got[0] != "kept" {
			t.Fatalf("CuratedImageRefs = %v, want [kept]", got)
		}
	})

	t.Run("fails a non-2xx answer", func(t *testing.T) {
		s := newLearningService(slog.New(slog.DiscardHandler))
		seed(s, "kept")

		err := s.handleHealthcheckOutcome(
			context.Background(), nil, &http.Response{StatusCode: http.StatusServiceUnavailable}, errors.New("server error"))
		if err == nil {
			t.Fatal("a non-2xx answer must fail the tick")
		}
		if got := s.CuratedImageRefs(); len(got) != 1 || got[0] != "kept" {
			t.Fatalf("CuratedImageRefs = %v, want [kept]", got)
		}
	})

	t.Run("fails when there is no response at all", func(t *testing.T) {
		s := newLearningService(slog.New(slog.DiscardHandler))

		if err := s.handleHealthcheckOutcome(context.Background(), nil, nil, errors.New("connection refused")); err == nil {
			t.Fatal("an error without a response must fail the tick")
		}
	})

	t.Run("lets a later answer override an earlier list", func(t *testing.T) {
		s := newLearningService(slog.New(slog.DiscardHandler))

		seed(s, "a")
		seed(s, "b")

		if got := s.CuratedImageRefs(); len(got) != 1 || got[0] != "b" {
			t.Fatalf("CuratedImageRefs = %v, want [b] after override", got)
		}
	})

	t.Run("hands out copies, not the cached slice", func(t *testing.T) {
		s := newLearningService(slog.New(slog.DiscardHandler))

		seed(s, "a", "b")

		got := s.CuratedImageRefs()
		got[0] = "mutated"
		if again := s.CuratedImageRefs(); again[0] != "a" {
			t.Fatalf("CuratedImageRefs = %v after caller mutation, want the cached [a b]", again)
		}
	})
}

// The update log is what makes a curated rotation diagnosable from a runner,
// so it must fire once per actual change and stay quiet on unchanged ticks.
func TestHealthcheckLogsCuratedListChanges(t *testing.T) {
	h := &captureHandler{}
	s := newLearningService(slog.New(h))

	for _, refs := range [][]string{{"a", "b"}, {"a", "b"}, {"a", "c"}} {
		if err := s.handleHealthcheckOutcome(context.Background(), refsPayload(refs...), okResponse(), nil); err != nil {
			t.Fatal(err)
		}
	}
	if got := h.count("Curated image list updated"); got != 2 {
		t.Fatalf("update logs = %d, want 2 (first learn plus one rotation), not one per tick", got)
	}
}
