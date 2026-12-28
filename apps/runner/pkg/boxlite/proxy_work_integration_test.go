//go:build boxlite_integration && boxlite_dev

// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"

	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/google/uuid"
)

type proxyObject = map[string]any

func nativeProxyFixture(t *testing.T, restartMetadata map[string]string) (context.Context, *Client, *ProxyTicket, *dto.CreateBoxDTO, func(proxyObject, *dto.CreateBoxDTO) proxyObject) {
	t.Helper()
	ctx, cancel := context.WithTimeout(t.Context(), 3*time.Minute)
	t.Cleanup(cancel)
	home, err := os.MkdirTemp("/tmp", "bp-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.RemoveAll(home) })
	c, err := NewClient(ctx, ClientConfig{HomeDir: home})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { c.Close() })
	ticket := ProxyTicket{Box: "proxytest001", Runner: uuid.NewString(), Organization: uuid.NewString()}
	t.Cleanup(func() { _ = c.runtime.ForceRemove(context.Background(), ticket.Box) })
	type object = proxyObject
	issue := func(command object, create *dto.CreateBoxDTO) object {
		t.Helper()
		data, err := json.Marshal(command)
		if err != nil {
			t.Fatal(err)
		}
		var metadata map[string]string
		if command["operation"] == "boot" && create == nil {
			metadata = restartMetadata
		}
		proof, err := c.RunProxy(ctx, ticket, data, create, metadata)
		if err != nil {
			t.Fatalf("%s: %v", command["operation"], err)
		}
		var parsed object
		if err = json.Unmarshal(proof, &parsed); err != nil {
			t.Fatal(err)
		}
		return parsed
	}
	create := &dto.CreateBoxDTO{Id: ticket.Box, Image: "alpine:3.21", CpuQuota: cpuQuota(1), MemoryQuota: 1, StorageQuota: 2,
		Entrypoint: []string{"sleep"}, Cmd: []string{"infinity"}, OutboundEnabled: boolPtr(true)}
	return ctx, c, &ticket, create, issue
}

func TestProxyNativeRestartAfterLostAcknowledgement(t *testing.T) {
	checkProxyRestart(t, false)
}

func TestProxyNativeRestartWithFilestore(t *testing.T) {
	checkProxyRestart(t, true)
}

func prepareProxyVolume(t *testing.T, c *Client, create *dto.CreateBoxDTO, metadata map[string]string) (*fakeFilestoreMounts, string) {
	t.Helper()
	base := t.TempDir()
	useVolumeMountBasePath(t, base)
	mounts := installFakeFilestoreMounts(t, c)
	ref := &dto.FilestoreRef{Instance: "ml-scratch", Server: "10.0.0.7", Export: "/vol1"}
	vol := dto.VolumeDTO{VolumeId: uuid.NewString(), MountPath: "/data", ReadOnly: true, Filestore: ref}
	create.Volumes = []dto.VolumeDTO{vol}
	data, err := json.Marshal(create.Volumes)
	if err != nil {
		t.Fatal(err)
	}
	metadata["volumes"] = string(data)
	root := filepath.Join(base, filestoreMountPrefix+ref.Instance)
	marker := filepath.Join(filestoreDataDir(root, vol.VolumeId), "marker")
	if err := os.MkdirAll(filepath.Dir(marker), 0755); err != nil {
		t.Fatal(err)
	}
	return mounts, marker
}

func checkProxyRestart(t *testing.T, withVolume bool) {
	t.Helper()
	metadata := make(map[string]string)
	ctx, c, ticket, create, issue := nativeProxyFixture(t, metadata)
	var mounts *fakeFilestoreMounts
	var marker string
	if withVolume {
		create.OutboundAllowNet = []string{"example.org:443"}
		create.OutboundDenyNet = []string{"1.1.1.1:8443"}
		mounts, marker = prepareProxyVolume(t, c, create, metadata)
	}
	type object = proxyObject
	registration := uuid.NewString()
	control := uuid.NewString()
	create.Env = map[string]string{"GUEST_CONTROL": control}
	user, password := uuid.NewString(), uuid.NewString()
	var previous any
	for round := range 2 {
		t.Logf("boot round %d", round+1)
		ticket.Attempt = uuid.NewString()
		epoch := uuid.NewString()
		gate := object{"epoch": epoch, "generation": ticket.Attempt}
		binding := object{"epoch": epoch, "registration_id": registration}
		route := object{"binding": binding, "scheme": "https", "host": "proxy.example.org", "port": 443,
			"doh_url": "https://dns.google/dns-query", "doh_address": "8.8.8.8:443"}
		route["credential"] = object{"username": user, "password": password}
		owner := object{"runner": ticket.Runner, "organization": ticket.Organization, "attempt": ticket.Attempt,
			"binding": binding, "udp": "blocked", "gate": gate}
		closed := issue(object{"operation": "boot", "runner": ticket.Runner, "organization": ticket.Organization,
			"route": route, "udp": "blocked", "previous": previous, "gate": gate}, create)
		if withVolume && !reflect.DeepEqual(closed["policy"], object{"mode": "enabled", "allow_net": []any{"example.org:443"}, "deny_net": []any{"1.1.1.1:8443"}, "udp": "blocked"}) {
			t.Fatal("extended rules did not survive disk restart")
		}
		if closed["attempt"] != ticket.Attempt || closed["recovery_gate"].(object)["closed"] != true {
			t.Fatal("boot is not closed")
		}
		opened := issue(object{"operation": "gate", "owner": owner, "action": "release"}, nil)
		if opened["attempt"] != ticket.Attempt || opened["recovery_gate"].(object)["closed"] != false {
			t.Fatal("release failed")
		}
		bx, err := c.getOrFetchBox(ctx, ticket.Box)
		if err != nil {
			t.Fatal(err)
		}
		env, err := bx.Exec(ctx, "env")
		if err != nil || env.ExitCode != 0 || env.StdoutTruncated || !strings.Contains(env.Stdout, "GUEST_CONTROL="+control) {
			t.Fatal("could not verify guest environment")
		}
		info, err := c.nativeBoxInfo(ctx, ticket.Box)
		if err != nil {
			t.Fatal(err)
		}
		command := "echo marked > /root/proxy-restart"
		if round > 0 {
			command = "grep -qx marked /root/proxy-restart"
		}
		result, err := bx.Exec(ctx, "sh", "-c", command)
		if err != nil || result.ExitCode != 0 {
			t.Fatalf("guest marker round %d: %v, %v", round, result, err)
		}
		if withVolume {
			if got := mounts.mounts.Load(); got != int64(round+1) {
				t.Fatalf("round %d prepared %d mounts", round, got)
			}
			want := uuid.NewString()
			if err := os.WriteFile(marker, []byte(want), 0644); err != nil {
				t.Fatal(err)
			}
			read, err := bx.Exec(ctx, "grep", "-qx", want, "/data/marker")
			if err != nil || read.ExitCode != 0 {
				t.Fatalf("guest could not read the current volume on round %d: %v, %v", round, read, err)
			}
		}
		// The primary committed, but both response deliveries were lost.
		// Its subsequent stop grant carries the same verified boot identity.
		stopped := issue(object{"operation": "stop", "owner": owner}, nil)
		if stopped["outcome"] != "stopped" {
			t.Fatal("missing stop proof")
		}
		evidence, err := json.Marshal([]any{info, closed, opened, stopped, env.Stdout})
		if err != nil {
			t.Fatal(err)
		}
		for _, secret := range []string{user, password, base64.StdEncoding.EncodeToString([]byte(user + ":" + password))} {
			if strings.Contains(string(evidence), secret) {
				t.Fatal("proxy credential escaped into Box info, a receipt or the guest environment")
			}
		}
		t.Logf("verified guest file and stop proof for round %d", round+1)
		if withVolume && round == 0 {
			// Lose the host mount between boots. Only NFS is simulated.
			mounts.mu.Lock()
			clear(mounts.mounted)
			mounts.mu.Unlock()
		}
		previous = ticket.Attempt
		if round == 0 && !withVolume {
			// The primary granted a restart, but its response never reached this Runner.
			ticket.Attempt = uuid.NewString()
			lostEpoch := uuid.NewString()
			lost := object{"runner": ticket.Runner, "organization": ticket.Organization,
				"gate": object{"epoch": lostEpoch, "generation": ticket.Attempt}, "attempt": ticket.Attempt,
				"binding": object{"epoch": lostEpoch, "registration_id": registration}, "udp": "blocked"}
			retire := object{"operation": "retire", "owner": lost, "preserve": true, "predecessor": owner}
			if proof := issue(retire, nil); proof["preserved"] != true {
				t.Fatal("missing preserved disk proof")
			}
			issue(retire, nil)
			retire["predecessor"] = lost
			raw, _ := json.Marshal(retire)
			if _, err := c.RunProxy(ctx, *ticket, raw, nil, nil); err == nil {
				t.Fatal("accepted an unrelated predecessor")
			}
		}
		create = nil
	}
}

func TestProxyNativeAbortRevokedBinding(t *testing.T) {
	ctx, c, ticket, create, issue := nativeProxyFixture(t, nil)
	if _, _, err := c.Create(DirectV2(ctx), *create); err != nil {
		t.Fatal(err)
	}
	type object = proxyObject
	ticket.Attempt = uuid.NewString()
	live := issue(object{"operation": "inspect"}, nil)
	initial := live["recovery_gate"].(object)
	gate := object{"epoch": initial["epoch"], "generation": initial["generation"]}
	binding := object{"epoch": gate["epoch"], "registration_id": uuid.NewString()}
	owner := object{"runner": ticket.Runner, "organization": ticket.Organization, "attempt": ticket.Attempt,
		"binding": binding, "udp": "blocked", "gate": gate}
	abort := object{"operation": "abort_update", "owner": owner, "previous": live["attempt"],
		"expected": live["policy"], "predecessor": nil}
	if got := issue(abort, nil); !reflect.DeepEqual(got, live) {
		t.Fatal("lost grant should leave the proven direct boot intact")
	}
	ticket.Attempt = uuid.NewString()
	owner["attempt"] = ticket.Attempt
	route := object{"binding": binding, "scheme": "https", "host": "proxy.example.org", "port": 443,
		"doh_url": "https://dns.google/dns-query", "doh_address": "8.8.8.8:443"}
	issue(object{"operation": "apply", "owner": owner, "previous": live["attempt"], "expected": live["policy"],
		"policy": object{"mode": "enabled", "allow_net": []string{}, "udp": "blocked"}, "route": route}, nil)
	for range 2 {
		result := issue(abort, nil)
		if result["outcome"] != "aborted" || !reflect.DeepEqual(result["owner"], owner) {
			t.Fatalf("invalid abort receipt: %v", result)
		}
	}
	if _, err := c.ProxyProof(ctx, ticket.Box); err == nil {
		t.Fatal("unconfirmed route survived revocation")
	}
}

func TestProxyNativeBindAndRelease(t *testing.T) {
	ctx, c, ticket, create, issue := nativeProxyFixture(t, nil)
	if _, _, err := c.Create(DirectV2(ctx), *create); err != nil {
		t.Fatal(err)
	}
	type object = proxyObject
	ticket.Attempt = uuid.NewString()
	live := issue(object{"operation": "inspect"}, nil)
	if live["binding"] != nil {
		t.Fatal("ordinary launch has a binding")
	}
	initial := live["recovery_gate"].(object)
	gate := object{"epoch": initial["epoch"], "generation": initial["generation"]}
	direct := live["policy"]
	for _, operation := range []string{"bind", "switch", "unbind"} {
		ticket.Attempt = uuid.NewString()
		t.Log(operation)
		owner := object{"runner": ticket.Runner, "organization": ticket.Organization, "attempt": ticket.Attempt,
			"binding": nil, "udp": nil, "gate": gate}
		var route object
		policy := direct
		if operation != "unbind" {
			binding := object{"epoch": gate["epoch"], "registration_id": uuid.NewString()}
			route = object{"binding": binding, "scheme": "https", "host": "proxy.example.org", "port": 443,
				"doh_url": "https://dns.google/dns-query", "doh_address": "8.8.8.8:443"}
			owner["binding"], owner["udp"] = binding, "proxy"
			policy = object{"mode": "enabled", "allow_net": []string{"example.org:443"}, "deny_net": []string{"1.1.1.1:8443"}, "udp": "proxy"}
		}
		installed := issue(object{"operation": "apply", "owner": owner, "previous": live["attempt"],
			"expected": live["policy"], "policy": policy, "route": route}, nil)
		if installed["attempt"] != ticket.Attempt {
			t.Fatalf("operation was not installed: %v", installed)
		}
		if operation == "unbind" {
			if installed["recovery_gate"].(object)["unbind_pending"] != true {
				t.Fatal("unbind opened without commit")
			}
			live = issue(object{"operation": "gate", "action": "settle_unbind", "owner": owner}, nil)
			if live["binding"] != nil || live["recovery_gate"].(object)["unbind_pending"] != false {
				t.Fatal("did not settle unbind")
			}
		} else {
			relay := installed["proxy_udp"].(object)
			if relay["phase"] != "installed_closed" {
				t.Fatal("UDP open before commit")
			}
			live = issue(object{"operation": "gate", "action": "release_udp", "owner": owner,
				"relay": object{"epoch": relay["epoch"], "generation": relay["generation"]}}, nil)
			if live["proxy_udp"].(object)["phase"] != "open" {
				t.Fatal("relay did not open")
			}
		}
	}
	if err := c.Stop(ctx, ticket.Box, false); err != nil {
		t.Fatal(err)
	}
}
