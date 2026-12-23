//go:build boxlite_dev

package boxlite

import (
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
)

func TestParseVmm(t *testing.T) {
	tests := []struct {
		raw     string
		want    boxlite.Vmm
		wantErr bool
	}{
		{raw: "", want: boxlite.VmmLibkrun},
		{raw: "   ", want: boxlite.VmmLibkrun},
		{raw: "libkrun", want: boxlite.VmmLibkrun},
		{raw: " libkrun ", want: boxlite.VmmLibkrun},
		{raw: "native", want: boxlite.VmmNative},
		{raw: " native\t", want: boxlite.VmmNative},
		{raw: "firecracker", wantErr: true},
		{raw: "Native", wantErr: true},
		{raw: "LIBKRUN", wantErr: true},
		{raw: "unknown", wantErr: true},
	}
	for _, tc := range tests {
		t.Run(tc.raw, func(t *testing.T) {
			got, err := parseVmm(tc.raw)
			if tc.wantErr {
				if err == nil || !strings.Contains(err.Error(), "BOXLITE_VMM") {
					t.Fatalf("parseVmm(%q) = (%q, %v), want error containing BOXLITE_VMM", tc.raw, got, err)
				}
				return
			}
			if err != nil {
				t.Fatalf("parseVmm(%q) unexpected error: %v", tc.raw, err)
			}
			if got != tc.want {
				t.Fatalf("parseVmm(%q) = %q, want %q", tc.raw, got, tc.want)
			}
		})
	}
}

func TestMemoryCheckpointSupportedMatrix(t *testing.T) {
	const kernel = "/opt/boxlite/kernels/vmlinux"
	tests := []struct {
		vmm        boxlite.Vmm
		kernelPath string
		goos       string
		goarch     string
		want       bool
	}{
		{vmm: boxlite.VmmNative, kernelPath: kernel, goos: "linux", goarch: "amd64", want: true},
		{vmm: boxlite.VmmNative, kernelPath: "", goos: "linux", goarch: "amd64", want: false},
		{vmm: boxlite.VmmNative, kernelPath: "   ", goos: "linux", goarch: "amd64", want: false},
		{vmm: boxlite.VmmNative, kernelPath: kernel, goos: "darwin", goarch: "arm64", want: false},
		{vmm: boxlite.VmmNative, kernelPath: kernel, goos: "linux", goarch: "arm64", want: false},
		{vmm: boxlite.VmmNative, kernelPath: kernel, goos: "darwin", goarch: "amd64", want: false},
		{vmm: boxlite.VmmNative, kernelPath: kernel, goos: "windows", goarch: "amd64", want: false},
		{vmm: boxlite.VmmLibkrun, kernelPath: kernel, goos: "linux", goarch: "amd64", want: false},
		{vmm: boxlite.VmmLibkrun, kernelPath: "", goos: "linux", goarch: "amd64", want: false},
		{vmm: boxlite.VmmLibkrun, kernelPath: kernel, goos: "darwin", goarch: "arm64", want: false},
		{vmm: boxlite.Vmm("firecracker"), kernelPath: kernel, goos: "linux", goarch: "amd64", want: false},
		{vmm: boxlite.Vmm("Native"), kernelPath: kernel, goos: "linux", goarch: "amd64", want: false},
		{vmm: boxlite.Vmm(""), kernelPath: kernel, goos: "linux", goarch: "amd64", want: false},
		{vmm: boxlite.Vmm(""), kernelPath: "", goos: "darwin", goarch: "arm64", want: false},
	}
	for _, tc := range tests {
		name := string(tc.vmm) + "/" + tc.kernelPath + "/" + tc.goos + "/" + tc.goarch
		t.Run(name, func(t *testing.T) {
			if got := memoryCheckpointSupported(tc.vmm, tc.kernelPath, tc.goos, tc.goarch); got != tc.want {
				t.Fatalf("memoryCheckpointSupported(%q, %q, %q, %q) = %t, want %t", tc.vmm, tc.kernelPath, tc.goos, tc.goarch, got, tc.want)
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
	if (&Client{vmm: boxlite.VmmLibkrun, kernelPath: "/opt/boxlite/kernels/vmlinux"}).MemoryCheckpointEnabled() {
		t.Fatal("libkrun client must not advertise memory checkpoint")
	}
	if (&Client{vmm: boxlite.VmmNative}).MemoryCheckpointEnabled() {
		t.Fatal("native client without kernel path must not advertise memory checkpoint")
	}
	if (&Client{vmm: boxlite.VmmNative, kernelPath: "   "}).MemoryCheckpointEnabled() {
		t.Fatal("native client with blank kernel path must not advertise memory checkpoint")
	}
	wantNative := runtime.GOOS == "linux" && runtime.GOARCH == "amd64"
	if got := (&Client{vmm: boxlite.VmmNative, kernelPath: "/opt/boxlite/kernels/vmlinux"}).MemoryCheckpointEnabled(); got != wantNative {
		t.Fatalf("native client MemoryCheckpointEnabled() = %t, want %t", got, wantNative)
	}
}

func TestNewClientValidatesVmm(t *testing.T) {
	t.Run("invalid VMM fails fast", func(t *testing.T) {
		client, err := NewClient(t.Context(), ClientConfig{
			HomeDir: t.TempDir(),
			VMM:     "firecracker",
		})
		if client != nil {
			client.Close()
		}
		if err == nil || !strings.Contains(err.Error(), "BOXLITE_VMM") {
			t.Fatalf("NewClient(VMM=firecracker) err = %v, want error containing BOXLITE_VMM", err)
		}
	})
	for _, kernel := range []string{"", "   "} {
		t.Run("native without kernel path/"+kernel, func(t *testing.T) {
			client, err := NewClient(t.Context(), ClientConfig{
				HomeDir:    t.TempDir(),
				VMM:        "native",
				KernelPath: kernel,
			})
			if client != nil {
				client.Close()
			}
			const want = "BOXLITE_VMM=native requires BOXLITE_KERNEL_PATH"
			if err == nil || !strings.Contains(err.Error(), want) {
				t.Fatalf("NewClient(VMM=native, KernelPath=%q) err = %v, want %q", kernel, err, want)
			}
		})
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

func TestNewClientNativeVmmWithKernelPath(t *testing.T) {
	kernel := filepath.Join(t.TempDir(), "vmlinux")
	if err := os.WriteFile(kernel, []byte("kernel"), 0o600); err != nil {
		t.Fatal(err)
	}
	client, err := NewClient(t.Context(), ClientConfig{
		HomeDir:    t.TempDir(),
		VMM:        " native ",
		KernelPath: kernel,
	})
	if err != nil {
		skipOrFailRuntimeStart(t, err)
	}
	defer client.Close()

	if client.vmm != boxlite.VmmNative {
		t.Fatalf("NewClient().vmm = %q, want %q", client.vmm, boxlite.VmmNative)
	}
	if client.kernelPath != kernel {
		t.Fatalf("NewClient().kernelPath = %q, want %q", client.kernelPath, kernel)
	}
	want := runtime.GOOS == "linux" && runtime.GOARCH == "amd64"
	if got := client.MemoryCheckpointEnabled(); got != want {
		t.Fatalf("native NewClient().MemoryCheckpointEnabled() = %t, want %t", got, want)
	}
}
