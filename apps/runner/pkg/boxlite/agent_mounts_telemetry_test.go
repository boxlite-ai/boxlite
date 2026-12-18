// SPDX-License-Identifier: AGPL-3.0-only

package boxlite

import (
	"os"
	"path/filepath"
	"testing"

	"github.com/boxlite-ai/runner/pkg/api/dto"
	"go.opentelemetry.io/otel/codes"
)

func TestAgentMountPlanningSpan(t *testing.T) {
	for _, tc := range []struct {
		name string
		want codes.Code
	}{{"unprovisioned", codes.Unset}, {"invalid release", codes.Error}} {
		t.Run(tc.name, func(t *testing.T) {
			recorder := spanRecorder(t)
			client := &Client{testAgentRoot: t.TempDir()}
			if tc.want == codes.Error {
				if err := os.MkdirAll(filepath.Join(client.testAgentRoot, openCodeTarget, "current"), 0o755); err != nil {
					t.Fatal(err)
				}
			}
			// End preparation after successful planning without requiring a VM.
			invalidCPU := 0.0
			req := dto.CreateBoxDTO{Id: "trace-box", CpuQuota: &invalidCPU}
			if _, _, err := client.Create(t.Context(), req); err == nil {
				t.Fatal("expected preparation to fail")
			}
			plan := findRecordedSpan(recorder, "box.plan_agent_mounts")
			prepare := findRecordedSpan(recorder, "box.create_prepare")
			if plan == nil || prepare == nil {
				t.Fatal("missing mount planning or create preparation span")
			}
			if plan.Parent().SpanID() != prepare.SpanContext().SpanID() ||
				plan.StartTime().Before(prepare.StartTime()) || plan.EndTime().After(prepare.EndTime()) {
				t.Fatal("mount planning must be nested in create preparation")
			}
			if plan.Status().Code != tc.want || prepare.Status().Code != codes.Error {
				t.Fatalf("planning status %v, preparation status %v", plan.Status(), prepare.Status())
			}
			requireSpanAttribute(t, plan, "box_id", req.Id)
			requireSpanExcludes(t, plan, client.testAgentRoot)
		})
	}
}
