// SPDX-License-Identifier: AGPL-3.0-only

package controllers

import (
	"context"
	"errors"
	"fmt"
	"net/http/httptest"
	"strings"
	"testing"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/gin-gonic/gin"
	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/codes"
	sdktrace "go.opentelemetry.io/otel/sdk/trace"
	"go.opentelemetry.io/otel/sdk/trace/tracetest"
	"go.opentelemetry.io/otel/trace"
)

type failedExecWriter struct{ *httptest.ResponseRecorder }

func (failedExecWriter) Write([]byte) (int, error) {
	return 0, errors.New("private write failure")
}

func TestBoxliteExecSyncTrace(t *testing.T) {
	for _, tc := range []struct {
		name      string
		lookupErr error
		runErr    error
		count     int
	}{
		{"success", nil, nil, 3},
		{"write_error", nil, nil, 3},
		{"missing", errors.New("private lookup"), nil, 1},
		{"timeout", nil, &sdk.Error{Code: sdk.ErrInternal, Message: "execution timed out"}, 2},
		{"cancelled", nil, context.Canceled, 2},
		{"failed", nil, errors.New("private failure"), 2},
	} {
		t.Run(tc.name, func(t *testing.T) {
			recorder := tracetest.NewSpanRecorder()
			provider := sdktrace.NewTracerProvider(sdktrace.WithSpanProcessor(recorder))
			defer provider.Shutdown(t.Context())
			defer otel.SetTracerProvider(otel.GetTracerProvider())
			otel.SetTracerProvider(provider)
			ctx, parent := provider.Tracer("test").Start(t.Context(), "request")
			defer parent.End()
			var lookup, run trace.SpanID
			withSyncExecTestStubs(t, func(ctx context.Context, _ string) (*sdk.Box, error) {
				lookup = trace.SpanContextFromContext(ctx).SpanID()
				return &sdk.Box{}, tc.lookupErr
			}, func(ctx context.Context, _ *sdk.Cmd) (*sdk.ExecResult, error) {
				run = trace.SpanContextFromContext(ctx).SpanID()
				return &sdk.ExecResult{Stdout: "private output", Stderr: "private error"}, tc.runErr
			}, nil)
			if tc.name == "write_error" {
				c, _ := gin.CreateTestContext(failedExecWriter{httptest.NewRecorder()})
				c.Request = httptest.NewRequestWithContext(ctx, "POST", "/exec", nil)
				boxliteExecSync(c, ExecRequest{Command: "private command"})
			} else {
				runExecRequest(t, ctx, `{"command":"private command","env":{"key":"private value"},"sync":true}`)
			}
			spans := recorder.Ended()
			if len(spans) != tc.count {
				t.Fatalf("ended %d stages, want %d", len(spans), tc.count)
			}
			if spans[0].SpanContext().SpanID() != lookup || (tc.count >= 2 && spans[1].SpanContext().SpanID() != run) {
				t.Fatal("SDK did not receive the stage context")
			}
			for i, span := range spans {
				want := []string{"box.exec.sync.lookup", "box.exec.sync.run", "box.exec.sync.response"}[i]
				if span.Name() != want || span.Parent().SpanID() != parent.SpanContext().SpanID() {
					t.Fatalf("stage %d: %s parent %v", i, span.Name(), span.Parent())
				}
				if (span.Status().Code == codes.Error) != (tc.name != "success" && i == tc.count-1) {
					t.Fatalf("%s: %v", want, span.Status())
				}
				if strings.Contains(fmt.Sprint(span.Attributes(), span.Status(), span.Events()), "private") {
					t.Fatalf("%s leaked payload data", want)
				}
			}
		})
	}
}
