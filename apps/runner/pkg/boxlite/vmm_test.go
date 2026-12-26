//go:build boxlite_dev

package boxlite

import (
	"os"
	"path/filepath"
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
}
