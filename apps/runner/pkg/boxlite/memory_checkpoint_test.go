//go:build boxlite_dev

package boxlite

import (
	"runtime"
	"testing"
)

func TestMemoryCheckpointSupportedMatrix(t *testing.T) {
	tests := []struct {
		engine string
		goos   string
		goarch string
		want   bool
	}{
		{engine: "libkrun", goos: "linux", goarch: "amd64", want: true},
		{engine: "libkrun", goos: "darwin", goarch: "arm64", want: true},
		{engine: "libkrun", goos: "linux", goarch: "arm64", want: false},
		{engine: "libkrun", goos: "darwin", goarch: "amd64", want: false},
		{engine: "libkrun", goos: "windows", goarch: "amd64", want: false},
		{engine: "native", goos: "linux", goarch: "amd64", want: false},
		{engine: "native", goos: "darwin", goarch: "arm64", want: false},
		{engine: "", goos: "linux", goarch: "amd64", want: false},
		{engine: "", goos: "darwin", goarch: "arm64", want: false},
	}
	for _, tc := range tests {
		name := tc.engine + "/" + tc.goos + "/" + tc.goarch
		t.Run(name, func(t *testing.T) {
			if got := memoryCheckpointSupported(tc.engine, tc.goos, tc.goarch); got != tc.want {
				t.Fatalf("memoryCheckpointSupported(%q, %q, %q) = %t, want %t", tc.engine, tc.goos, tc.goarch, got, tc.want)
			}
		})
	}
}

func TestClientMemoryCheckpointEnabledFailClosed(t *testing.T) {
	var nilClient *Client
	if nilClient.MemoryCheckpointEnabled() {
		t.Fatal("nil client must not advertise memory checkpoint")
	}
	if (&Client{}).MemoryCheckpointEnabled() {
		t.Fatal("zero-value client must not advertise memory checkpoint")
	}
}

func TestNewClientMemoryCheckpointEnabledIgnoresNativeVmmExperimentalToken(t *testing.T) {
	want := memoryCheckpointSupported("libkrun", runtime.GOOS, runtime.GOARCH)
	for _, features := range []string{"", "native-vmm"} {
		t.Run("features="+features, func(t *testing.T) {
			client, err := NewClient(t.Context(), ClientConfig{
				HomeDir:              t.TempDir(),
				ExperimentalFeatures: features,
			})
			if err != nil {
				skipOrFailRuntimeStart(t, err)
			}
			defer client.Close()

			if got := client.MemoryCheckpointEnabled(); got != want {
				t.Fatalf("NewClient(features=%q).MemoryCheckpointEnabled() = %t, want %t", features, got, want)
			}
		})
	}
}
