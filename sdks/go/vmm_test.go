package boxlite

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
)

func TestVmmConstants(t *testing.T) {
	if string(VmmLibkrun) != "libkrun" {
		t.Errorf("VmmLibkrun = %q, want %q", VmmLibkrun, "libkrun")
	}
	if string(VmmNative) != "native" {
		t.Errorf("VmmNative = %q, want %q", VmmNative, "native")
	}
}

func TestAdvancedOptionsSetVmm(t *testing.T) {
	advanced, err := NewAdvancedBoxOptions()
	if err != nil {
		t.Fatalf("NewAdvancedBoxOptions: %v", err)
	}
	defer advanced.Close()

	for _, vmm := range []Vmm{VmmLibkrun, VmmNative, ""} {
		if err := advanced.SetVmm(vmm); err != nil {
			t.Fatalf("SetVmm(%q) unexpected error: %v", vmm, err)
		}
	}

	// Set a valid VMM, then verify invalid inputs fail with ErrInvalidArgument.
	if err := advanced.SetVmm(VmmNative); err != nil {
		t.Fatalf("SetVmm(VmmNative): %v", err)
	}
	for _, invalid := range []Vmm{
		Vmm("firecracker"),
		Vmm("NATIVE"),
		Vmm("unknown"),
		Vmm("native\x00extra"),
	} {
		err := advanced.SetVmm(invalid)
		if !IsInvalidArgument(err) {
			t.Errorf("SetVmm(%q) = %v, want ErrInvalidArgument", invalid, err)
		}
	}

	cfg := &boxConfig{}
	WithAdvancedOptions(advanced)(cfg)
	if err := buildAndFreeCOptions("alpine:latest", cfg); err != nil {
		t.Fatalf("buildAndFreeCOptions with vmm: %v", err)
	}

	// Checkpoint mutual exclusion: combining WithCheckpoint and WithAdvancedOptions(vmm) fails.
	checkpointCfg := &boxConfig{}
	WithCheckpoint("base")(checkpointCfg)
	WithAdvancedOptions(advanced)(checkpointCfg)
	if err := buildAndFreeCOptions("", checkpointCfg); !IsInvalidArgument(err) {
		t.Fatalf("checkpoint + vmm advanced options: got %v, want ErrInvalidArgument", err)
	}

	// Closed and nil handles are rejected.
	advanced.Close()
	if err := advanced.SetVmm(VmmLibkrun); err == nil {
		t.Fatal("SetVmm on closed handle should fail")
	}
	var nilAdvanced *AdvancedBoxOptions
	if err := nilAdvanced.SetVmm(VmmLibkrun); err == nil {
		t.Fatal("SetVmm on nil handle should fail")
	}
}

func TestVmmRestRejectedAndInfoEmpty(t *testing.T) {
	var mu sync.Mutex
	var createBodies []map[string]any

	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		switch {
		case r.Method == http.MethodPost && r.URL.Path == "/v1/boxes":
			var body map[string]any
			if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
				t.Errorf("decode create body: %v", err)
			}
			mu.Lock()
			createBodies = append(createBodies, body)
			mu.Unlock()

			_ = json.NewEncoder(w).Encode(map[string]any{
				"box_id":     "box-default",
				"name":       "default-demo",
				"status":     "configured",
				"created_at": "2026-12-21T00:00:00Z",
				"updated_at": "2026-12-21T00:00:00Z",
				"image":      "alpine:latest",
				"cpus":       1,
				"memory_mib": 256,
			})

		case r.Method == http.MethodGet && r.URL.Path == "/v1/boxes/box-default":
			_ = json.NewEncoder(w).Encode(map[string]any{
				"box_id":     "box-default",
				"name":       "default-demo",
				"status":     "stopped",
				"created_at": "2026-12-21T00:00:00Z",
				"updated_at": "2026-12-21T00:00:00Z",
				"image":      "alpine:latest",
				"cpus":       1,
				"memory_mib": 256,
			})

		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer server.Close()

	rt, err := NewRest(BoxliteRestOptions{URL: server.URL})
	if err != nil {
		t.Fatalf("NewRest: %v", err)
	}
	defer rt.Close()

	ctx := context.Background()

	// 1) Explicit VMM selection is local-only: REST rejects both VmmNative and VmmLibkrun
	// with ErrUnsupported without sending a request to the server.
	adv, err := NewAdvancedBoxOptions()
	if err != nil {
		t.Fatalf("NewAdvancedBoxOptions: %v", err)
	}
	defer adv.Close()

	for _, vmm := range []Vmm{VmmNative, VmmLibkrun} {
		if err := adv.SetVmm(vmm); err != nil {
			t.Fatalf("SetVmm(%q): %v", vmm, err)
		}
		// Failed invalid SetVmm must leave the previous VMM intact.
		if err := adv.SetVmm(Vmm("invalid")); !IsInvalidArgument(err) {
			t.Fatalf("SetVmm(invalid) = %v, want ErrInvalidArgument", err)
		}

		box, err := rt.Create(ctx, "alpine:latest", WithName("rest-vmm"), WithAdvancedOptions(adv))
		if err == nil {
			box.Close()
			t.Fatalf("Create over REST with vmm=%q unexpectedly succeeded", vmm)
		}
		var sdkErr *Error
		if !errors.As(err, &sdkErr) || sdkErr.Code != ErrUnsupported {
			t.Fatalf("Create over REST with vmm=%q: got %v, want ErrUnsupported", vmm, err)
		}
		if !strings.Contains(err.Error(), "only supported by the local runtime") {
			t.Fatalf("Create over REST with vmm=%q: unexpected error message %v", vmm, err)
		}
	}

	mu.Lock()
	rejectedRequests := len(createBodies)
	mu.Unlock()
	if rejectedRequests != 0 {
		t.Fatalf("REST Create with explicit vmm hit server %d times, want 0", rejectedRequests)
	}

	// 2) Reset VMM to "" -> REST Create succeeds, omits vmm on wire, and GetInfo returns empty Vmm.
	if err := adv.SetVmm(""); err != nil {
		t.Fatalf("SetVmm(\"\"): %v", err)
	}
	defaultBox, err := rt.Create(ctx, "alpine:latest", WithName("default-demo"), WithAdvancedOptions(adv))
	if err != nil {
		t.Fatalf("Create default box over REST: %v", err)
	}
	defer defaultBox.Close()

	defaultInfo, err := rt.GetInfo(ctx, "box-default")
	if err != nil {
		t.Fatalf("GetInfo(box-default): %v", err)
	}
	if defaultInfo.Vmm != "" {
		t.Fatalf("defaultInfo.Vmm = %q, want empty over REST", defaultInfo.Vmm)
	}

	mu.Lock()
	defer mu.Unlock()
	if len(createBodies) != 1 {
		t.Fatalf("create request count = %d, want 1", len(createBodies))
	}
	if advBody, ok := createBodies[0]["advanced"].(map[string]any); ok {
		if _, hasVmm := advBody["vmm"]; hasVmm {
			t.Fatalf("reset vmm must be omitted on wire, got advanced = %#v", advBody)
		}
	}
}
