package boxlite

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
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

func TestVmmRestRoundTripAndBoxInfo(t *testing.T) {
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
			callIdx := len(createBodies)
			mu.Unlock()

			resp := map[string]any{
				"box_id":     "box-native",
				"name":       "native-demo",
				"status":     "configured",
				"created_at": "2026-12-21T00:00:00Z",
				"updated_at": "2026-12-21T00:00:00Z",
				"image":      "alpine:latest",
				"cpus":       1,
				"memory_mib": 256,
			}
			if callIdx == 1 {
				resp["vmm"] = "native"
			} else {
				resp["box_id"] = "box-default"
				resp["name"] = "default-demo"
			}
			_ = json.NewEncoder(w).Encode(resp)

		case r.Method == http.MethodGet && r.URL.Path == "/v1/boxes/box-native":
			_ = json.NewEncoder(w).Encode(map[string]any{
				"box_id":     "box-native",
				"name":       "native-demo",
				"status":     "running",
				"created_at": "2026-12-21T00:00:00Z",
				"updated_at": "2026-12-21T00:00:00Z",
				"image":      "alpine:latest",
				"cpus":       1,
				"memory_mib": 256,
				"vmm":        "native",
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

	// 1) Explicit VmmNative (verify failed invalid SetVmm doesn't overwrite it).
	adv, err := NewAdvancedBoxOptions()
	if err != nil {
		t.Fatalf("NewAdvancedBoxOptions: %v", err)
	}
	defer adv.Close()
	if err := adv.SetVmm(VmmNative); err != nil {
		t.Fatalf("SetVmm(VmmNative): %v", err)
	}
	if err := adv.SetVmm(Vmm("invalid")); !IsInvalidArgument(err) {
		t.Fatalf("SetVmm(invalid) = %v, want ErrInvalidArgument", err)
	}

	nativeBox, err := rt.Create(ctx, "alpine:latest", WithName("native-demo"), WithAdvancedOptions(adv))
	if err != nil {
		t.Fatalf("Create native box: %v", err)
	}
	defer nativeBox.Close()

	nativeInfo, err := nativeBox.Info(ctx)
	if err != nil {
		t.Fatalf("nativeBox.Info: %v", err)
	}
	if nativeInfo.Vmm != VmmNative {
		t.Fatalf("nativeInfo.Vmm = %q, want %q", nativeInfo.Vmm, VmmNative)
	}

	// 2) Reset VMM to "" -> omitted on wire, server omits vmm -> BoxInfo.Vmm == "".
	if err := adv.SetVmm(""); err != nil {
		t.Fatalf("SetVmm(\"\"): %v", err)
	}
	defaultBox, err := rt.Create(ctx, "alpine:latest", WithName("default-demo"), WithAdvancedOptions(adv))
	if err != nil {
		t.Fatalf("Create default box: %v", err)
	}
	defer defaultBox.Close()

	defaultInfo, err := rt.GetInfo(ctx, "box-default")
	if err != nil {
		t.Fatalf("GetInfo(box-default): %v", err)
	}
	if defaultInfo.Vmm != "" {
		t.Fatalf("defaultInfo.Vmm = %q, want empty", defaultInfo.Vmm)
	}

	mu.Lock()
	defer mu.Unlock()
	if len(createBodies) != 2 {
		t.Fatalf("create request count = %d, want 2", len(createBodies))
	}
	adv1, ok := createBodies[0]["advanced"].(map[string]any)
	if !ok || adv1["vmm"] != "native" {
		t.Fatalf("first create request advanced = %#v, want vmm=native", createBodies[0]["advanced"])
	}
	if adv2, ok := createBodies[1]["advanced"].(map[string]any); ok {
		if _, hasVmm := adv2["vmm"]; hasVmm {
			t.Fatalf("reset vmm must be omitted on wire, got advanced = %#v", adv2)
		}
	}
}
