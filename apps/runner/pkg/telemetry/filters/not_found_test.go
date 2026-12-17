// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package filters

import (
	"context"
	"errors"
	"slices"
	"testing"

	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/codes"
	sdktrace "go.opentelemetry.io/otel/sdk/trace"
	"go.opentelemetry.io/otel/sdk/trace/tracetest"
	semconv "go.opentelemetry.io/otel/semconv/v1.37.0"
)

type recordingExporter struct {
	spans tracetest.SpanStubs
}

func (e *recordingExporter) ExportSpans(ctx context.Context, spans []sdktrace.ReadOnlySpan) error {
	e.spans = tracetest.SpanStubsFromReadOnlySpans(spans)
	return ctx.Err()
}

func (e *recordingExporter) Shutdown(ctx context.Context) error { return ctx.Err() }

func TestNotFoundFilterPreservesBatchAndOnlyClears404Errors(t *testing.T) {
	failed := sdktrace.Status{Code: codes.Error, Description: "request failed"}
	ok := sdktrace.Status{Code: codes.Ok}
	notFound := semconv.HTTPResponseStatusCode(404)
	batch := tracetest.SpanStubs{
		{Name: "current", Status: failed, Attributes: []attribute.KeyValue{attribute.String("route", "/box"), notFound}},
		{Name: "legacy", Status: failed, Attributes: []attribute.KeyValue{attribute.Int("http.status_code", 404)}},
		{Name: "server error", Status: failed, Attributes: []attribute.KeyValue{semconv.HTTPResponseStatusCode(500)}},
		{Name: "not HTTP", Status: failed, Attributes: []attribute.KeyValue{attribute.Int("other.code", 404)}},
		{Name: "handled", Status: ok, Attributes: []attribute.KeyValue{notFound}},
	}
	input := batch.Snapshots()
	next := &recordingExporter{}
	exporter := (&NotFoundExporterFilter{}).Apply(next)
	if err := exporter.ExportSpans(t.Context(), input); err != nil {
		t.Fatal(err)
	}
	if len(next.spans) != len(batch) {
		t.Fatalf("exported %d of %d spans", len(next.spans), len(batch))
	}
	want := []sdktrace.Status{{}, {}, failed, failed, ok}
	for i, span := range next.spans {
		if span.Name != batch[i].Name || !slices.Equal(span.Attributes, batch[i].Attributes) || span.Status != want[i] {
			t.Errorf("span %d: got %q %v %+v, want %q %v %+v", i, span.Name, span.Attributes, span.Status, batch[i].Name, batch[i].Attributes, want[i])
		}
		if input[i].Status() != batch[i].Status {
			t.Errorf("filter mutated input span %q", batch[i].Name)
		}
	}
}

func TestNotFoundFilterForwardsExporterErrors(t *testing.T) {
	exporter := (&NotFoundExporterFilter{}).Apply(&recordingExporter{})
	ctx, cancel := context.WithCancel(t.Context())
	cancel()
	if err := exporter.ExportSpans(ctx, nil); !errors.Is(err, context.Canceled) {
		t.Errorf("export: %v", err)
	}
	if err := exporter.Shutdown(ctx); !errors.Is(err, context.Canceled) {
		t.Errorf("shutdown: %v", err)
	}
}
