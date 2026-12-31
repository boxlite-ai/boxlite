package dto

import (
	"context"
	"encoding/base64"
	"os"
	"slices"
	"syscall"
	"testing"
	"testing/synctest"
	"time"
)

func TestDualStackPlacement(t *testing.T) {
	t.Setenv(networkEnv, "")
	if err := os.Unsetenv(networkEnv); err != nil {
		t.Fatal(err)
	}
	t.Setenv("GCP_PROJECT_ID", "")
	t.Setenv("BOXLITE_GUEST_DUAL_STACK", "1")
	compiled := []string{ExtendedOutboundCapability}
	if !slices.Contains(LiveCapabilities(compiled), DualStackCapability) || len(compiled) != 1 {
		t.Fatal("local live advertisement")
	}
	for rule, want := range map[string]bool{"example.org:443": false, "[::ffff:192.0.2.1]:80": false, "::ffff:c000:200/120": false, "[2606:4700::/32]:443": true, "2606:4700::1": true} {
		for _, p := range []OutboundNetworkPolicy{{AllowNet: []string{rule}}, {DenyNet: []string{rule}}} {
			if p.RequiresNativeIPv6() != want {
				t.Errorf("unexpected classification of %s", rule)
			}
		}
	}
	t.Setenv("BOXLITE_GUEST_DUAL_STACK", "1")
	t.Setenv("GCP_PROJECT_ID", "project")
	if ValidateNetworkScope() == nil || DualStackReady() {
		t.Fatal("missing managed scope fell back to local")
	}
	t.Setenv(networkEnv, base64.RawURLEncoding.EncodeToString([]byte(`{"stage":"dev","version":1,"runner":"10.0.0.0/16","cloud_run":"10.1.0.0/16","managed_proxy":"10.2.0.0/16","gke_pods":"10.3.0.0/16","gke_services":"10.4.0.0/16","private_services":"10.5.0.0/16"}`)))
	if err := ValidateNetworkScope(); err != nil {
		t.Fatal(err)
	}
	if slices.Contains(LiveCapabilities(append(CompiledCapabilities(), DualStackCapability)), DualStackCapability) {
		t.Fatal("stale capability")
	}
	t.Setenv(networkEnv, "bad")
	if ValidateNetworkScope() == nil {
		t.Fatal("malformed scope")
	}
}

func TestCompactNetworkScope(t *testing.T) {
	for _, tc := range []struct {
		extra string
		valid bool
	}{
		{"", true},
		{`,"runner_ipv6":"2600:1900::/64"`, true},
		{`,"runner_ipv6":"2600:1900::1/64"`, false},
		{`,"unknown":true`, false},
	} {
		raw := `{"stage":"dev","version":1,"runner":"10.0.0.0/16"` + tc.extra + `}`
		t.Setenv(networkEnv, base64.RawURLEncoding.EncodeToString([]byte(raw)))
		if err := ValidateNetworkScope(); (err == nil) != tc.valid {
			t.Errorf("scope %s returned %v", raw, err)
		}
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
	old := readinessSlots
	defer func() { readinessSlots = old }()
	acquired := make(chan struct{}, 1)
	readinessSlots = acquired
	result := make(chan bool, 1)
	go func() { result <- DualStackReady() }()
	select {
	case ready := <-result:
		if ready {
			t.Fatal("unverified kernel advertised")
		}
	case <-time.After(2 * time.Second):
		t.Fatal("heartbeat blocked by unresponsive kernel file")
	}

	// The kernel reader outlives the caller, even if another test replaces the pool.
	readinessSlots = make(chan struct{}, 1)
	readinessSlots <- struct{}{}
	file, err := os.OpenFile(pipe, os.O_RDWR|syscall.O_NONBLOCK, 0)
	if err != nil {
		t.Fatal(err)
	}
	defer file.Close()
	select {
	case acquired <- struct{}{}:
		if len(readinessSlots) != 1 {
			t.Fatal("worker consumed a replacement pool slot")
		}
	case <-time.After(2 * time.Second):
		t.Fatal("worker failed to release its original slot")
	}
}

func TestDualStackBusyReadiness(t *testing.T) {
	t.Setenv(networkEnv, "")
	if err := os.Unsetenv(networkEnv); err != nil {
		t.Fatal(err)
	}
	t.Setenv("GCP_PROJECT_ID", "")
	t.Setenv("BOXLITE_GUEST_DUAL_STACK", "1")
	synctest.Test(t, func(t *testing.T) {
		old := readinessSlots
		readinessSlots = make(chan struct{}, 4)
		defer func() { readinessSlots = old }()
		for range cap(readinessSlots) {
			readinessSlots <- struct{}{}
		}
		ctx, cancel := context.WithCancel(t.Context())
		defer cancel()
		waiting, aborted := make(chan bool, 1), make(chan bool, 1)
		go func() { waiting <- DualStackReadyContext(t.Context()) }()
		go func() { aborted <- DualStackReadyContext(ctx) }()
		synctest.Wait()
		if len(waiting)+len(aborted) != 0 {
			t.Fatal("probe rejected before deadline")
		}
		cancel()
		if <-aborted {
			t.Fatal("cancelled probe advertised readiness")
		}
		<-readinessSlots
		if !<-waiting {
			t.Fatal("did not use freed slot")
		}
		synctest.Wait()
		if len(readinessSlots) != 3 {
			t.Fatal("probe leaked slot")
		}
	})
}
