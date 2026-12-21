// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

package healthcheck

import (
	"context"
	"io"
	"log/slog"
	"net/http"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"testing/synctest"
	"time"

	api "github.com/boxlite-ai/boxlite/libs/api-client-go"
	"github.com/boxlite-ai/runner/internal/metrics"
	"github.com/boxlite-ai/runner/internal/testutil"
)

// The curated-image handback rides the healthcheck response body and is the
// trigger for startup image prewarm. A decode regression here is fully
// silent — prewarm just never starts on any runner while every other test
// stays green — so each branch of the parse-and-cache contract is pinned:
// cache a non-empty list, keep the previous one when the answer carries
// nothing (older control plane, missing field, malformed body), let a later
// answer override, and hand out copies rather than the cached slice.
func TestHealthcheckLearnCuratedImageRefs(t *testing.T) {
	const refsBody = `{"curatedImageRefs":["a","b"]}`
	const noFieldBody = `{"appVersion":"v0.0.0-dev"}`

	seed := func(s *Service) {
		s.curatedMu.Lock()
		s.curatedRefs = []string{"kept"}
		s.curatedMu.Unlock()
	}

	t.Run("caches a non-empty list", func(t *testing.T) {
		s := newCuratedRefsService(t, func() (int, string) { return 200, refsBody })

		if err := s.sendHealthcheck(context.Background()); err != nil {
			t.Fatal(err)
		}
		got := s.CuratedImageRefs()
		if len(got) != 2 || got[0] != "a" || got[1] != "b" {
			t.Fatalf("CuratedImageRefs = %v, want [a b]", got)
		}
	})

	t.Run("hands out nil before any answer arrived", func(t *testing.T) {
		s := newCuratedRefsService(t, func() (int, string) { return 200, refsBody })

		if got := s.CuratedImageRefs(); got != nil {
			t.Fatalf("CuratedImageRefs = %v before the first answer, want nil", got)
		}
	})

	t.Run("keeps the previous list when the answer has no curated field", func(t *testing.T) {
		s := newCuratedRefsService(t, func() (int, string) { return 200, noFieldBody })
		seed(s)

		if err := s.sendHealthcheck(context.Background()); err != nil {
			t.Fatal(err)
		}
		if got := s.CuratedImageRefs(); len(got) != 1 || got[0] != "kept" {
			t.Fatalf("CuratedImageRefs = %v, want [kept]", got)
		}
	})

	// A control plane predating the handback answers with an empty body: the
	// generated client decodes no payload, so Execute succeeds with none and
	// the payload guard keeps the previous list instead of failing the tick.
	t.Run("keeps the previous list when an older control plane answers empty", func(t *testing.T) {
		s := newCuratedRefsService(t, func() (int, string) { return 200, "" })
		seed(s)

		if err := s.sendHealthcheck(context.Background()); err != nil {
			t.Fatalf("an empty 2xx body must be tolerated as success without refs: %v", err)
		}
		if got := s.CuratedImageRefs(); len(got) != 1 || got[0] != "kept" {
			t.Fatalf("CuratedImageRefs = %v, want [kept]", got)
		}
	})

	t.Run("keeps the previous list on a malformed body", func(t *testing.T) {
		s := newCuratedRefsService(t, func() (int, string) { return 200, `{"curatedImageRefs":[` })
		seed(s)

		if err := s.sendHealthcheck(context.Background()); err != nil {
			t.Fatalf("a malformed 2xx body must be tolerated as success without refs: %v", err)
		}
		if got := s.CuratedImageRefs(); len(got) != 1 || got[0] != "kept" {
			t.Fatalf("CuratedImageRefs = %v, want [kept]", got)
		}
	})

	t.Run("lets a later answer override an earlier list", func(t *testing.T) {
		responses := []string{
			`{"curatedImageRefs":["a"]}`,
			`{"curatedImageRefs":["b"]}`,
		}
		var attempt atomic.Int32
		s := newCuratedRefsService(t, func() (int, string) {
			i := int(attempt.Add(1))
			if i > len(responses) {
				i = len(responses)
			}
			return 200, responses[i-1]
		})

		if err := s.sendHealthcheck(context.Background()); err != nil {
			t.Fatal(err)
		}
		if got := s.CuratedImageRefs(); len(got) != 1 || got[0] != "a" {
			t.Fatalf("CuratedImageRefs = %v, want [a]", got)
		}
		if err := s.sendHealthcheck(context.Background()); err != nil {
			t.Fatal(err)
		}
		if got := s.CuratedImageRefs(); len(got) != 1 || got[0] != "b" {
			t.Fatalf("CuratedImageRefs = %v, want [b] after override", got)
		}
	})

	t.Run("hands out copies, not the cached slice", func(t *testing.T) {
		s := newCuratedRefsService(t, func() (int, string) { return 200, refsBody })
		if err := s.sendHealthcheck(context.Background()); err != nil {
			t.Fatal(err)
		}

		got := s.CuratedImageRefs()
		got[0] = "mutated"
		if again := s.CuratedImageRefs(); again[0] != "a" {
			t.Fatalf("CuratedImageRefs = %v after caller mutation, want the cached [a b]", again)
		}
	})
}

func newCuratedRefsService(t *testing.T, body func() (int, string)) *Service {
	t.Helper()
	return newCuratedRefsServiceWithLog(t, body, slog.New(slog.DiscardHandler))
}

func newCuratedRefsServiceWithLog(t *testing.T, body func() (int, string), log *slog.Logger) *Service {
	t.Helper()
	client := testutil.NewLocalClient(t)
	t.Cleanup(func() { _ = client.Close() })
	collector := metrics.NewCollector(metrics.CollectorConfig{
		Logger:                             slog.New(slog.DiscardHandler),
		Boxlite:                            client,
		BoxliteHomeDir:                     client.HomeDir(),
		WindowSize:                         1,
		CPUUsageSnapshotInterval:           time.Second,
		AllocatedResourcesSnapshotInterval: time.Minute,
	})
	// Prime the CPU ring on virtual time so Collect succeeds on its first
	// attempt; on an empty ring every sendHealthcheck below would burn
	// Collect's full 30-second retry budget. The native runtime stays
	// outside the bubble (same as healthcheck_send_test.go).
	synctest.Test(t, func(t *testing.T) {
		ctx, cancel := context.WithCancel(t.Context())
		defer cancel()
		collector.Start(ctx)
		synctest.Wait()
		time.Sleep(time.Second)
		synctest.Wait()
	})
	var attempt atomic.Int32
	cfg := api.NewConfiguration()
	cfg.Servers[0].URL = "http://api.test"
	cfg.HTTPClient = &http.Client{Transport: heartbeatTransport(func(req *http.Request) (*http.Response, error) {
		status, bodyStr := body()
		_ = attempt.Add(1)
		_, _ = io.Copy(io.Discard, req.Body)
		return &http.Response{
			StatusCode: status,
			Body:       io.NopCloser(strings.NewReader(bodyStr)),
			Header:     http.Header{"Content-Type": {"application/json"}},
		}, nil
	})}
	return &Service{
		log:       log,
		client:    api.NewAPIClient(cfg),
		boxlite:   client,
		collector: collector,
		timeout:   30 * time.Second,
	}
}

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

// The update log is what makes a curated rotation diagnosable from a runner,
// so it must fire once per actual change and stay quiet on unchanged ticks.
func TestHealthcheckLogsCuratedListChanges(t *testing.T) {
	responses := []string{
		`{"curatedImageRefs":["a","b"]}`,
		`{"curatedImageRefs":["a","b"]}`,
		`{"curatedImageRefs":["a","c"]}`,
	}
	var attempt atomic.Int32
	h := &captureHandler{}
	s := newCuratedRefsServiceWithLog(t, func() (int, string) {
		i := min(int(attempt.Add(1)), len(responses))
		return 200, responses[i-1]
	}, slog.New(h))

	for range 3 {
		if err := s.sendHealthcheck(context.Background()); err != nil {
			t.Fatal(err)
		}
	}
	if got := h.count("Curated image list updated"); got != 2 {
		t.Fatalf("update logs = %d, want 2 (first learn plus one rotation), not one per tick", got)
	}
}
