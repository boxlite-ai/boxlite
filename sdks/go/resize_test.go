package boxlite

import (
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"testing"
)

func TestBoxResizeRoundTrip(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if mountTestMetadataFor(w, r, "running") {
			return
		}
		var body map[string]float64
		if r.Method != "POST" || r.URL.Path != "/v1/boxes/box1/resize" || json.NewDecoder(r.Body).Decode(&body) != nil ||
			body["cpus"] != 2.5 || body["memory_mib"] != 1024 || body["disk_size_gb"] != 20 {
			t.Errorf("unexpected %s %s: %v", r.Method, r.URL, body)
		}
		_, _ = fmt.Fprint(w, `{"disk_size_gb":20,"cpus":2.5,"memory_mib":1024}`)
	}))
	defer server.Close()
	ctx := t.Context()
	runtime, box := openTestRestBox(t, ctx, server.URL)
	defer runtime.Close()
	if info, err := box.Info(ctx); err != nil || info.DiskSizeGB != 10 {
		t.Fatalf("Info: %+v, %v", info, err)
	}
	cpu, mem, disk := 2.5, uint32(1024), uint64(20)
	res, err := box.Resize(ctx, ResizeOptions{CPUs: &cpu, MemoryMiB: &mem, DiskSizeGB: &disk})
	if err != nil || res.DiskSizeGB != disk || res.CPUs == nil || *res.CPUs != cpu || res.MemoryMiB == nil || *res.MemoryMiB != mem {
		t.Fatalf("Resize: %+v, %v", res, err)
	}
}
