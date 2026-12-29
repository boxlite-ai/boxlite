package config

import "testing"

func TestKernelPathFromOperatorEnvironment(t *testing.T) {
	previous := config
	config = nil
	t.Cleanup(func() { config = previous })
	t.Setenv("BOXLITE_API_URL", "https://api.example.test")
	t.Setenv("BOXLITE_RUNNER_TOKEN", "test-runner")
	t.Setenv("RUNNER_DOMAIN", "127.0.0.1")
	t.Setenv("BOXLITE_KERNEL_PATH", "/opt/boxlite/kernels/test/kernel.bin")
	got, err := GetConfig()
	if err != nil {
		t.Fatal(err)
	}
	if got.KernelPath != "/opt/boxlite/kernels/test/kernel.bin" {
		t.Fatal("runner discarded BOXLITE_KERNEL_PATH")
	}
}

func TestNativeKernelPathFromOperatorEnvironment(t *testing.T) {
	previous := config
	config = nil
	t.Cleanup(func() { config = previous })
	t.Setenv("BOXLITE_API_URL", "https://api.example.test")
	t.Setenv("BOXLITE_RUNNER_TOKEN", "test-runner")
	t.Setenv("RUNNER_DOMAIN", "127.0.0.1")
	t.Setenv("BOXLITE_KERNEL_PATH", "/opt/boxlite/kernels/libkrun/kernel.bin")
	t.Setenv("BOXLITE_NATIVE_KERNEL_PATH", "/opt/boxlite/kernels/native/vmlinux")
	got, err := GetConfig()
	if err != nil {
		t.Fatal(err)
	}
	if got.KernelPath != "/opt/boxlite/kernels/libkrun/kernel.bin" {
		t.Fatalf("got KernelPath=%q, want libkrun kernel path", got.KernelPath)
	}
	if got.NativeKernelPath != "/opt/boxlite/kernels/native/vmlinux" {
		t.Fatalf("got NativeKernelPath=%q, want BOXLITE_NATIVE_KERNEL_PATH", got.NativeKernelPath)
	}
}
