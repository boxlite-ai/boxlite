//go:build boxlite_dev

package boxlite

import (
	"bytes"
	"errors"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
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
			if err != nil {
				if strings.Contains(err.Error(), "BOXLITE_KERNEL_PATH") {
					t.Fatalf("NewClient(VMM=native, KernelPath=%q) rejected missing legacy kernel path: %v", kernel, err)
				}
				skipOrFailRuntimeStart(t, err)
			}
			defer client.Close()
			if client.vmm != boxlite.VmmNative {
				t.Fatalf("NewClient().vmm = %q, want %q", client.vmm, boxlite.VmmNative)
			}
			if client.kernelPath != "" {
				t.Fatalf("NewClient().kernelPath = %q, want empty", client.kernelPath)
			}
		})
	}
	t.Run("native ignores legacy kernel path", func(t *testing.T) {
		var logs bytes.Buffer
		logger := slog.New(slog.NewTextHandler(&logs, nil))
		legacy := filepath.Join(t.TempDir(), "legacy-missing-vmlinux")
		t.Setenv("BOXLITE_KERNEL_PATH", legacy)
		client, err := NewClient(t.Context(), ClientConfig{
			Logger:     logger,
			HomeDir:    t.TempDir(),
			VMM:        "native",
			KernelPath: legacy,
		})
		if err != nil {
			if strings.Contains(err.Error(), "BOXLITE_KERNEL_PATH") {
				t.Fatalf("NewClient(VMM=native) validated legacy BOXLITE_KERNEL_PATH: %v", err)
			}
			skipOrFailRuntimeStart(t, err)
		}
		defer client.Close()
		if client.kernelPath != "" {
			t.Fatalf("NewClient().kernelPath = %q, want empty", client.kernelPath)
		}
		if got := os.Getenv("BOXLITE_KERNEL_PATH"); got != legacy {
			t.Fatalf("BOXLITE_KERNEL_PATH env = %q, want preserved %q", got, legacy)
		}
		if !strings.Contains(logs.String(), "BOXLITE_KERNEL_PATH") {
			t.Fatalf("expected structured log mentioning ignored BOXLITE_KERNEL_PATH, got %q", logs.String())
		}
	})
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
	var logs bytes.Buffer
	logger := slog.New(slog.NewTextHandler(&logs, nil))
	kernel := filepath.Join(t.TempDir(), "vmlinux")
	if err := os.WriteFile(kernel, []byte("kernel"), 0o600); err != nil {
		t.Fatal(err)
	}
	client, err := NewClient(t.Context(), ClientConfig{
		Logger:     logger,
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
	if client.kernelPath != "" {
		t.Fatalf("NewClient().kernelPath = %q, want empty (legacy BOXLITE_KERNEL_PATH ignored)", client.kernelPath)
	}
	if !strings.Contains(logs.String(), "BOXLITE_KERNEL_PATH") || !strings.Contains(logs.String(), "custom-kernel") {
		t.Fatalf("expected structured log mentioning ignored BOXLITE_KERNEL_PATH and custom-kernel support, got %q", logs.String())
	}
}

func TestNewClientNativeVmmWithNativeKernelPath(t *testing.T) {
	var logs bytes.Buffer
	logger := slog.New(slog.NewTextHandler(&logs, nil))
	legacy := filepath.Join(t.TempDir(), "legacy-missing")
	nativeKernel := filepath.Join(t.TempDir(), "vmlinux")
	if err := os.WriteFile(nativeKernel, []byte("native-kernel"), 0o600); err != nil {
		t.Fatal(err)
	}
	client, err := NewClient(t.Context(), ClientConfig{
		Logger:           logger,
		HomeDir:          t.TempDir(),
		VMM:              " native ",
		KernelPath:       legacy,
		NativeKernelPath: nativeKernel,
	})
	if err != nil {
		skipOrFailRuntimeStart(t, err)
	}
	defer client.Close()

	if client.vmm != boxlite.VmmNative {
		t.Fatalf("NewClient().vmm = %q, want %q", client.vmm, boxlite.VmmNative)
	}
	if client.kernelPath != "" {
		t.Fatalf("NewClient().kernelPath = %q, want empty (legacy BOXLITE_KERNEL_PATH ignored)", client.kernelPath)
	}
	if client.nativeKernelPath != nativeKernel {
		t.Fatalf("NewClient().nativeKernelPath = %q, want %q", client.nativeKernelPath, nativeKernel)
	}
	if !strings.Contains(logs.String(), "BOXLITE_KERNEL_PATH") || !strings.Contains(logs.String(), "BOXLITE_NATIVE_KERNEL_PATH") {
		t.Fatalf("expected log mentioning ignored BOXLITE_KERNEL_PATH and BOXLITE_NATIVE_KERNEL_PATH, got %q", logs.String())
	}
}

func TestNewClientLibkrunStoresBothKernelPaths(t *testing.T) {
	dir := t.TempDir()
	libkrunKernel := filepath.Join(dir, "libkrun-kernel")
	nativeKernel := filepath.Join(dir, "native-vmlinux")
	if err := os.WriteFile(libkrunKernel, []byte("libkrun-kernel"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(nativeKernel, []byte("native-kernel"), 0o600); err != nil {
		t.Fatal(err)
	}
	client, err := NewClient(t.Context(), ClientConfig{
		HomeDir:          t.TempDir(),
		VMM:              "libkrun",
		KernelPath:       libkrunKernel,
		NativeKernelPath: nativeKernel,
	})
	if err != nil {
		skipOrFailRuntimeStart(t, err)
	}
	defer client.Close()

	if client.vmm != boxlite.VmmLibkrun {
		t.Fatalf("NewClient().vmm = %q, want %q", client.vmm, boxlite.VmmLibkrun)
	}
	if client.kernelPath != libkrunKernel {
		t.Fatalf("NewClient().kernelPath = %q, want %q", client.kernelPath, libkrunKernel)
	}
	if client.nativeKernelPath != nativeKernel {
		t.Fatalf("NewClient().nativeKernelPath = %q, want %q", client.nativeKernelPath, nativeKernel)
	}
}

func TestKernelSelectionAndCustomKernelFeature(t *testing.T) {
	t.Run("native with legacy BOXLITE_KERNEL_PATH retains custom-kernel and leaves effective kernel empty", func(t *testing.T) {
		c := &Client{vmm: boxlite.VmmNative, kernelPath: "/legacy/vmlinux"}
		if got := c.kernelPathForVmm(boxlite.VmmNative); got != "" {
			t.Fatalf("kernelPathForVmm(native) = %q, want empty", got)
		}
		features := buildRuntimeFeatures("nested-virtualization", "/legacy/vmlinux", "")
		if !slices.Contains(features, "custom-kernel") {
			t.Fatalf("expected custom-kernel feature in %v when legacy BOXLITE_KERNEL_PATH is set", features)
		}
		if !slices.Contains(features, "nested-virtualization") {
			t.Fatalf("expected nested-virtualization feature preserved in %v", features)
		}
	})
	t.Run("native with empty or whitespace kernel paths omits custom-kernel", func(t *testing.T) {
		c := &Client{vmm: boxlite.VmmNative}
		if got := c.kernelPathForVmm(boxlite.VmmNative); got != "" {
			t.Fatalf("kernelPathForVmm(native) = %q, want empty", got)
		}
		for _, tc := range []struct {
			kernelPath       string
			nativeKernelPath string
		}{
			{"", ""},
			{"   ", ""},
			{"", "\t  "},
			{"   ", "\t  "},
		} {
			features := buildRuntimeFeatures("nested-virtualization", tc.kernelPath, tc.nativeKernelPath)
			if slices.Contains(features, "custom-kernel") {
				t.Fatalf("buildRuntimeFeatures(kernel=%q, native=%q) unexpectedly included custom-kernel: %v", tc.kernelPath, tc.nativeKernelPath, features)
			}
			if !slices.Contains(features, "nested-virtualization") {
				t.Fatalf("buildRuntimeFeatures(kernel=%q, native=%q) dropped nested-virtualization: %v", tc.kernelPath, tc.nativeKernelPath, features)
			}
		}
	})
	t.Run("native with native kernel path enables custom-kernel and selects native kernel", func(t *testing.T) {
		c := &Client{vmm: boxlite.VmmNative, nativeKernelPath: "/opt/native/vmlinux"}
		if got := c.kernelPathForVmm(boxlite.VmmNative); got != "/opt/native/vmlinux" {
			t.Fatalf("kernelPathForVmm(native) = %q, want /opt/native/vmlinux", got)
		}
		for _, legacy := range []string{"", "/legacy/vmlinux"} {
			if features := buildRuntimeFeatures("", legacy, "/opt/native/vmlinux"); !slices.Contains(features, "custom-kernel") {
				t.Fatalf("expected custom-kernel feature in %v for legacy=%q", features, legacy)
			}
		}
		deduped := buildRuntimeFeatures("custom-kernel, nested-virtualization", "/legacy/vmlinux", "/opt/native/vmlinux")
		count := 0
		for _, f := range deduped {
			if f == "custom-kernel" {
				count++
			}
		}
		if count != 1 {
			t.Fatalf("expected single custom-kernel entry in %v, got %d", deduped, count)
		}
	})
	t.Run("libkrun routes libkrun to BOXLITE_KERNEL_PATH and native to BOXLITE_NATIVE_KERNEL_PATH", func(t *testing.T) {
		c := &Client{vmm: boxlite.VmmLibkrun, kernelPath: "/opt/libkrun/kernel", nativeKernelPath: "/opt/native/vmlinux"}
		if got := c.kernelPathForVmm(boxlite.VmmLibkrun); got != "/opt/libkrun/kernel" {
			t.Fatalf("kernelPathForVmm(libkrun) = %q, want /opt/libkrun/kernel", got)
		}
		if got := c.kernelPathForVmm(boxlite.VmmNative); got != "/opt/native/vmlinux" {
			t.Fatalf("kernelPathForVmm(native) = %q, want /opt/native/vmlinux", got)
		}
		if features := buildRuntimeFeatures("", "/opt/libkrun/kernel", ""); !slices.Contains(features, "custom-kernel") {
			t.Fatalf("expected custom-kernel feature in %v", features)
		}
		empty := &Client{vmm: boxlite.VmmLibkrun}
		if got := empty.kernelPathForVmm(boxlite.VmmLibkrun); got != "" {
			t.Fatalf("kernelPathForVmm(libkrun, empty) = %q, want empty", got)
		}
		if got := empty.kernelPathForVmm(boxlite.VmmNative); got != "" {
			t.Fatalf("kernelPathForVmm(native, empty) = %q, want empty", got)
		}
		if features := buildRuntimeFeatures("nested-virtualization", "", ""); slices.Contains(features, "custom-kernel") {
			t.Fatalf("unexpected custom-kernel feature in %v when libkrun kernel paths are empty", features)
		}
	})
}

func TestCreateWithMountsOmitsKernelPathWhenEffectiveKernelEmpty(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		http.NotFound(w, r)
	}))
	defer server.Close()
	rest, err := boxlite.NewRest(boxlite.BoxliteRestOptions{URL: server.URL})
	if err != nil {
		t.Fatal(err)
	}
	defer rest.Close()

	request := dto.CreateBoxDTO{
		Id: "native-embedded", Image: "alpine:latest", CpuQuota: cpuQuota(1),
		SkipStart: boolPtr(true), OutboundEnabled: boolPtr(false),
	}
	probe := &Client{
		runtime:          rest,
		homeDir:          t.TempDir(),
		vmm:              boxlite.VmmNative,
		nativeKernelPath: "",
	}
	_, _, err = probe.Create(t.Context(), request)
	var nativeErr *boxlite.Error
	// REST validation checks kernel before vmm, so reaching the vmm error proves
	// SetVmm(native) was forwarded while SetKernelPath was omitted.
	if !errors.As(err, &nativeErr) || nativeErr.Code != boxlite.ErrUnsupported || !strings.Contains(err.Error(), "vmm selection (advanced.vmm)") {
		t.Fatalf("native box with empty effective nativeKernelPath = %v, want unsupported vmm selection error", err)
	}

	nativeKernel := filepath.Join(t.TempDir(), "vmlinux")
	if err := os.WriteFile(nativeKernel, []byte("native-kernel"), 0o600); err != nil {
		t.Fatal(err)
	}
	probe.nativeKernelPath = nativeKernel
	_, _, err = probe.Create(t.Context(), request)
	if !errors.As(err, &nativeErr) || nativeErr.Code != boxlite.ErrUnsupported || !strings.Contains(err.Error(), "custom kernels") {
		t.Fatalf("native box with BOXLITE_NATIVE_KERNEL_PATH did not forward nativeKernelPath: %v", err)
	}
}

func TestPerBoxNativeVmmKernelSelection(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		http.NotFound(w, r)
	}))
	defer server.Close()
	rest, err := boxlite.NewRest(boxlite.BoxliteRestOptions{URL: server.URL})
	if err != nil {
		t.Fatal(err)
	}
	defer rest.Close()

	dir := t.TempDir()
	libkrunKernel := filepath.Join(dir, "libkrun-kernel")
	nativeKernel := filepath.Join(dir, "native-vmlinux")
	if err := os.WriteFile(libkrunKernel, []byte("libkrun-kernel"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(nativeKernel, []byte("native-kernel"), 0o600); err != nil {
		t.Fatal(err)
	}

	tests := []struct {
		name             string
		nativeKernelPath string
		nativeVmm        bool
		wantErrSubstr    string
		wantKernelPath   string
	}{
		{
			name:             "libkrun runner per-box native omits BOXLITE_KERNEL_PATH",
			nativeKernelPath: "",
			nativeVmm:        true,
			wantErrSubstr:    "vmm selection (advanced.vmm)",
			wantKernelPath:   "",
		},
		{
			name:             "libkrun runner ordinary box keeps BOXLITE_KERNEL_PATH",
			nativeKernelPath: "",
			nativeVmm:        false,
			wantErrSubstr:    "custom kernels",
			wantKernelPath:   libkrunKernel,
		},
		{
			name:             "libkrun runner per-box native uses BOXLITE_NATIVE_KERNEL_PATH",
			nativeKernelPath: nativeKernel,
			nativeVmm:        true,
			wantErrSubstr:    "custom kernels",
			wantKernelPath:   nativeKernel,
		},
		{
			name:             "libkrun runner ordinary box keeps BOXLITE_KERNEL_PATH when native kernel set",
			nativeKernelPath: nativeKernel,
			nativeVmm:        false,
			wantErrSubstr:    "custom kernels",
			wantKernelPath:   libkrunKernel,
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			probe := &Client{
				runtime:          rest,
				homeDir:          t.TempDir(),
				vmm:              boxlite.VmmLibkrun,
				kernelPath:       libkrunKernel,
				nativeKernelPath: tc.nativeKernelPath,
			}
			effectiveVmm := probe.vmm
			if tc.nativeVmm {
				effectiveVmm = boxlite.VmmNative
			}
			if got := probe.kernelPathForVmm(effectiveVmm); got != tc.wantKernelPath {
				t.Fatalf("kernelPathForVmm(%s) = %q, want %q", effectiveVmm, got, tc.wantKernelPath)
			}
			request := dto.CreateBoxDTO{
				Id: "per-box-vmm", Image: "alpine:latest", CpuQuota: cpuQuota(1),
				SkipStart: boolPtr(true), OutboundEnabled: boolPtr(false),
				NativeVmm: tc.nativeVmm,
			}
			_, _, err := probe.Create(t.Context(), request)
			var nativeErr *boxlite.Error
			// REST validation checks kernel before vmm.
			if !errors.As(err, &nativeErr) || nativeErr.Code != boxlite.ErrUnsupported || !strings.Contains(err.Error(), tc.wantErrSubstr) {
				t.Fatalf("Create(nativeVmm=%t) err = %v, want unsupported error containing %q", tc.nativeVmm, err, tc.wantErrSubstr)
			}
		})
	}
}
