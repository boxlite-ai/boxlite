package dto

import (
	"encoding/base64"
	"os"
	"syscall"
	"testing"
	"time"
)

func TestDualStackPlacement(t *testing.T) {
	t.Setenv(networkEnv, "")
	if err := os.Unsetenv(networkEnv); err != nil {
		t.Fatal(err)
	}
	t.Setenv("GCP_PROJECT_ID", "")
	t.Setenv("BOXLITE_GUEST_DUAL_STACK", "1")
	if !DualStackReady() {
		t.Fatal("local dual stack unavailable")
	}
	t.Setenv("GCP_PROJECT_ID", "project")
	if ValidateNetworkScope() == nil || DualStackReady() {
		t.Fatal("missing managed scope fell back to local")
	}
	t.Setenv(networkEnv, base64.RawURLEncoding.EncodeToString([]byte(`{"stage":"dev","version":1,"runner":"10.0.0.0/16","cloud_run":"10.1.0.0/16","managed_proxy":"10.2.0.0/16","gke_pods":"10.3.0.0/16","gke_services":"10.4.0.0/16","private_services":"10.5.0.0/16"}`)))
	if err := ValidateNetworkScope(); err != nil {
		t.Fatal(err)
	}
	if DualStackReady() {
		t.Fatal("stale capability")
	}
	t.Setenv(networkEnv, "bad")
	if ValidateNetworkScope() == nil {
		t.Fatal("malformed scope")
	}
}

func TestDualStackPlacementBlockedKernel(t *testing.T) {
	pipe := t.TempDir() + "/kernel"
	if err := syscall.Mkfifo(pipe, 0600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("BOXLITE_KERNEL_PATH", pipe)
	t.Setenv(networkEnv, base64.RawURLEncoding.EncodeToString([]byte(`{"stage":"dev","version":1,"runner":"10.0.0.0/16","runner_ipv6":"2001:db8::/64","cloud_run":"10.1.0.0/16","managed_proxy":"10.2.0.0/16","gke_pods":"10.3.0.0/16","gke_services":"10.4.0.0/16","private_services":"10.5.0.0/16"}`)))
	if err := ValidateNetworkScope(); err != nil {
		t.Fatal(err)
	}
	result := make(chan bool, 1)
	go func() { result <- DualStackReady() }()
	defer func() {
		file, err := os.OpenFile(pipe, os.O_RDWR|syscall.O_NONBLOCK, 0)
		if err != nil {
			t.Error(err)
			return
		}
		file.Close()
	}()
	select {
	case ready := <-result:
		if ready {
			t.Fatal("unverified kernel advertised")
		}
	case <-time.After(2 * time.Second):
		t.Fatal("heartbeat blocked by unresponsive kernel file")
	}
}
