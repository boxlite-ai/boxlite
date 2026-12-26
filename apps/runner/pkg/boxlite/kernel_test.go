package boxlite

import (
	"context"
	"path/filepath"
	"strings"
	"testing"
)

func TestKernelPathRejectsInvalidOperatorConfiguration(t *testing.T) {
	for _, path := range []string{"relative/kernel", filepath.Join(t.TempDir(), "missing"), t.TempDir()} {
		client, err := NewClient(context.Background(), ClientConfig{HomeDir: t.TempDir(), KernelPath: path})
		if err == nil {
			client.Close()
			t.Fatalf("accepted %q", path)
		}
		if !strings.Contains(err.Error(), "BOXLITE_KERNEL_PATH") {
			t.Fatal(err)
		}
	}
}

func TestNativeKernelPathRejectsInvalidOperatorConfiguration(t *testing.T) {
	legacy := filepath.Join(t.TempDir(), "legacy-missing")
	for _, tc := range []struct {
		name       string
		vmm        string
		kernelPath string
	}{
		{name: "native", vmm: "native", kernelPath: legacy},
		{name: "libkrun", vmm: "libkrun", kernelPath: ""},
		{name: "default", vmm: "", kernelPath: ""},
	} {
		t.Run(tc.name, func(t *testing.T) {
			for _, path := range []string{"relative/vmlinux", filepath.Join(t.TempDir(), "missing"), t.TempDir()} {
				client, err := NewClient(context.Background(), ClientConfig{
					HomeDir:          t.TempDir(),
					VMM:              tc.vmm,
					KernelPath:       tc.kernelPath,
					NativeKernelPath: path,
				})
				if err == nil {
					client.Close()
					t.Fatalf("accepted %q", path)
				}
				if !strings.Contains(err.Error(), "BOXLITE_NATIVE_KERNEL_PATH") {
					t.Fatalf("err = %v, want error containing BOXLITE_NATIVE_KERNEL_PATH", err)
				}
			}
		})
	}
}

func TestNativeIgnoresInvalidLegacyKernelPath(t *testing.T) {
	for _, path := range []string{"relative/legacy", filepath.Join(t.TempDir(), "missing"), t.TempDir()} {
		client, err := NewClient(context.Background(), ClientConfig{
			HomeDir:              t.TempDir(),
			VMM:                  "native",
			KernelPath:           path,
			ExperimentalFeatures: "unknown-startup-feature",
		})
		if client != nil {
			client.Close()
		}
		if err == nil || !strings.Contains(err.Error(), "unknown-startup-feature") {
			t.Fatalf("NewClient(VMM=native, KernelPath=%q) err = %v, want runtime feature validation error", path, err)
		}
	}
}
