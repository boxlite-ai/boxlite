//go:build boxlite_dev

package boxlite

import (
	"runtime"
	"testing"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
)

func TestMemoryCheckpointSupportedMatrix(t *testing.T) {
	tests := []struct {
		vmm    boxlite.Vmm
		goos   string
		goarch string
		want   bool
	}{
		{vmm: boxlite.VmmNative, goos: "linux", goarch: "amd64", want: true},
		{vmm: boxlite.VmmNative, goos: "darwin", goarch: "arm64", want: false},
		{vmm: boxlite.VmmNative, goos: "linux", goarch: "arm64", want: false},
		{vmm: boxlite.VmmNative, goos: "darwin", goarch: "amd64", want: false},
		{vmm: boxlite.VmmNative, goos: "windows", goarch: "amd64", want: false},
		{vmm: boxlite.VmmLibkrun, goos: "linux", goarch: "amd64", want: false},
		{vmm: boxlite.VmmLibkrun, goos: "darwin", goarch: "arm64", want: false},
		{vmm: boxlite.Vmm("firecracker"), goos: "linux", goarch: "amd64", want: false},
		{vmm: boxlite.Vmm("Native"), goos: "linux", goarch: "amd64", want: false},
		{vmm: boxlite.Vmm(""), goos: "linux", goarch: "amd64", want: false},
		{vmm: boxlite.Vmm(""), goos: "darwin", goarch: "arm64", want: false},
	}
	for _, tc := range tests {
		name := string(tc.vmm) + "/" + tc.goos + "/" + tc.goarch
		t.Run(name, func(t *testing.T) {
			if got := memoryCheckpointSupported(tc.vmm, tc.goos, tc.goarch); got != tc.want {
				t.Fatalf("memoryCheckpointSupported(%q, %q, %q) = %t, want %t", tc.vmm, tc.goos, tc.goarch, got, tc.want)
			}
		})
	}
}

func TestClientMemoryCheckpointEnabled(t *testing.T) {
	var nilClient *Client
	if nilClient.MemoryCheckpointEnabled() {
		t.Fatal("nil client must not advertise memory checkpoint")
	}
	if (&Client{}).MemoryCheckpointEnabled() {
		t.Fatal("zero-value client must not advertise memory checkpoint")
	}
	if (&Client{vmm: boxlite.VmmLibkrun}).MemoryCheckpointEnabled() {
		t.Fatal("libkrun client must not advertise memory checkpoint")
	}
	wantNative := runtime.GOOS == "linux" && runtime.GOARCH == "amd64"
	if got := (&Client{vmm: boxlite.VmmNative}).MemoryCheckpointEnabled(); got != wantNative {
		t.Fatalf("native client MemoryCheckpointEnabled() = %t, want %t", got, wantNative)
	}
}

func TestNewClientDefaultsToLibkrunVmm(t *testing.T) {
	client, err := NewClient(t.Context(), ClientConfig{
		HomeDir: t.TempDir(),
	})
	if err != nil {
		skipOrFailRuntimeStart(t, err)
	}
	defer client.Close()

	if client.vmm != boxlite.VmmLibkrun {
		t.Fatalf("NewClient().vmm = %q, want %q", client.vmm, boxlite.VmmLibkrun)
	}
	if client.MemoryCheckpointEnabled() {
		t.Fatal("default NewClient() using libkrun must not advertise memory checkpoint")
	}
}
