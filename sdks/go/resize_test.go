package boxlite

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"
)

func TestBoxResizeRoundTrip(t *testing.T) {
	const wantCpus = 2.5
	const wantMem = uint32(1024)
	const wantDisk = uint64(20)

	var seenBody map[string]any
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		switch {
		case r.URL.Path == "/v1/config":
			_, _ = fmt.Fprint(w, `{"capabilities":{}}`)
		case r.URL.Path == "/v1/boxes/box1" && r.Method == http.MethodGet:
			_, _ = fmt.Fprint(w, `{"box_id":"box1","status":"running","image":"alpine:latest","cpus":1,"memory_mib":512,"disk_size_gb":10,"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}`)
		case r.URL.Path == "/v1/boxes/box1/resize" && r.Method == http.MethodPost:
			if err := json.NewDecoder(r.Body).Decode(&seenBody); err != nil {
				t.Errorf("decode resize body: %v", err)
				w.WriteHeader(http.StatusBadRequest)
				return
			}
			_, _ = fmt.Fprintf(w, `{"disk_size_gb":%d,"cpus":%v,"max_cpus":8,"memory_mib":%d}`, wantDisk, wantCpus, wantMem)
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer server.Close()

	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	runtime, err := NewRest(BoxliteRestOptions{URL: server.URL})
	if err != nil {
		t.Fatal(err)
	}
	defer runtime.Close()

	box, err := runtime.Get(ctx, "box1")
	if err != nil {
		t.Fatal(err)
	}
	defer box.Close()

	info, err := box.Info(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if info.DiskSizeGB != 10 {
		t.Fatalf("BoxInfo.DiskSizeGB = %d, want 10", info.DiskSizeGB)
	}

	cpus := wantCpus
	mem := wantMem
	disk := wantDisk
	res, err := box.Resize(ctx, ResizeOptions{
		CPUs:       &cpus,
		MemoryMiB:  &mem,
		DiskSizeGB: &disk,
	})
	if err != nil {
		t.Fatalf("Resize failed: %v", err)
	}
	if res.DiskSizeGB != wantDisk || res.CPUs == nil || *res.CPUs != wantCpus || res.MemoryMiB == nil || *res.MemoryMiB != wantMem || res.MaxCPUs != 8 {
		t.Fatalf("Resize returned %+v", res)
	}
	if seenBody["cpus"] != wantCpus || seenBody["memory_mib"] != float64(wantMem) || seenBody["disk_size_gb"] != float64(wantDisk) {
		t.Fatalf("unexpected request body: %+v", seenBody)
	}
}
