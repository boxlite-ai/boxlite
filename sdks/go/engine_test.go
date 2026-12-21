package boxlite

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"sync"
	"testing"
)

func TestEngineConstants(t *testing.T) {
	if string(EngineLibkrun) != "libkrun" {
		t.Errorf("EngineLibkrun = %q, want %q", EngineLibkrun, "libkrun")
	}
	if string(EngineNative) != "native" {
		t.Errorf("EngineNative = %q, want %q", EngineNative, "native")
	}
}

func TestAdvancedOptionsSetEngine(t *testing.T) {
	advanced, err := NewAdvancedBoxOptions()
	if err != nil {
		t.Fatalf("NewAdvancedBoxOptions: %v", err)
	}
	defer advanced.Close()

	for _, engine := range []Engine{EngineLibkrun, EngineNative, ""} {
		if err := advanced.SetEngine(engine); err != nil {
			t.Fatalf("SetEngine(%q) unexpected error: %v", engine, err)
		}
	}

	// Set a valid engine, then verify invalid inputs fail with ErrInvalidArgument.
	if err := advanced.SetEngine(EngineNative); err != nil {
		t.Fatalf("SetEngine(EngineNative): %v", err)
	}
	for _, invalid := range []Engine{
		Engine("firecracker"),
		Engine("NATIVE"),
		Engine("unknown"),
		Engine("native\x00extra"),
	} {
		err := advanced.SetEngine(invalid)
		if !IsInvalidArgument(err) {
			t.Errorf("SetEngine(%q) = %v, want ErrInvalidArgument", invalid, err)
		}
	}

	cfg := &boxConfig{}
	WithAdvancedOptions(advanced)(cfg)
	if err := buildAndFreeCOptions("alpine:latest", cfg); err != nil {
		t.Fatalf("buildAndFreeCOptions with engine: %v", err)
	}

	// Checkpoint mutual exclusion: combining WithCheckpoint and WithAdvancedOptions(engine) fails.
	checkpointCfg := &boxConfig{}
	WithCheckpoint("base")(checkpointCfg)
	WithAdvancedOptions(advanced)(checkpointCfg)
	if err := buildAndFreeCOptions("", checkpointCfg); !IsInvalidArgument(err) {
		t.Fatalf("checkpoint + engine advanced options: got %v, want ErrInvalidArgument", err)
	}

	// Closed and nil handles are rejected.
	advanced.Close()
	if err := advanced.SetEngine(EngineLibkrun); err == nil {
		t.Fatal("SetEngine on closed handle should fail")
	}
	var nilAdvanced *AdvancedBoxOptions
	if err := nilAdvanced.SetEngine(EngineLibkrun); err == nil {
		t.Fatal("SetEngine on nil handle should fail")
	}
}

func TestEngineRestRoundTripAndBoxInfo(t *testing.T) {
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
				resp["engine"] = "native"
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
				"engine":     "native",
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

	// 1) Explicit EngineNative (verify failed invalid SetEngine doesn't overwrite it).
	adv, err := NewAdvancedBoxOptions()
	if err != nil {
		t.Fatalf("NewAdvancedBoxOptions: %v", err)
	}
	defer adv.Close()
	if err := adv.SetEngine(EngineNative); err != nil {
		t.Fatalf("SetEngine(EngineNative): %v", err)
	}
	if err := adv.SetEngine(Engine("invalid")); !IsInvalidArgument(err) {
		t.Fatalf("SetEngine(invalid) = %v, want ErrInvalidArgument", err)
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
	if nativeInfo.Engine != EngineNative {
		t.Fatalf("nativeInfo.Engine = %q, want %q", nativeInfo.Engine, EngineNative)
	}

	// 2) Reset engine to "" -> omitted on wire, server omits engine -> BoxInfo.Engine == "".
	if err := adv.SetEngine(""); err != nil {
		t.Fatalf("SetEngine(\"\"): %v", err)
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
	if defaultInfo.Engine != "" {
		t.Fatalf("defaultInfo.Engine = %q, want empty", defaultInfo.Engine)
	}

	mu.Lock()
	defer mu.Unlock()
	if len(createBodies) != 2 {
		t.Fatalf("create request count = %d, want 2", len(createBodies))
	}
	adv1, ok := createBodies[0]["advanced"].(map[string]any)
	if !ok || adv1["engine"] != "native" {
		t.Fatalf("first create request advanced = %#v, want engine=native", createBodies[0]["advanced"])
	}
	if adv2, ok := createBodies[1]["advanced"].(map[string]any); ok {
		if _, hasEngine := adv2["engine"]; hasEngine {
			t.Fatalf("reset engine must be omitted on wire, got advanced = %#v", adv2)
		}
	}
}
