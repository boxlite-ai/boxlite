//go:build boxlite_integration && boxlite_dev

// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"context"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/boxlite-ai/runner/pkg/checkpoint"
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

func TestProxyNativeJournalWriteFailure(t *testing.T) {
	ctx, c, ticket, create, issue := nativeProxyFixture(t, nil)
	useVolumeMountBasePath(t, t.TempDir())
	ticket.Attempt = uuid.NewString()
	epoch := uuid.NewString()
	create.SkipStart = boolPtr(true)
	digest := sha256.Sum256([]byte(ticket.Box))
	path := filepath.Join(c.checkpointOperations().Root, hex.EncodeToString(digest[:])+".json.boot")
	if err := os.MkdirAll(path, 0700); err != nil {
		t.Fatal(err)
	}
	launch := &v2Launch{owner: checkpoint.ProxyBoot{Box: ticket.Box, Runner: ticket.Runner, Attempt: ticket.Attempt, Epoch: epoch}}
	id, _, err := c.Create(context.WithValue(ctx, v2LaunchKey{}, launch), *create)
	if err == nil || id == "" || id != launch.owner.Native {
		t.Fatalf("expected an unclaimed native allocation, got %q: %v", id, err)
	}
	if err := os.Remove(path); err != nil {
		t.Fatal(err)
	}
	c.forgetBox(ticket.Box)
	owner := proxyObject{"runner": ticket.Runner, "organization": ticket.Organization, "attempt": ticket.Attempt,
		"gate": proxyObject{"epoch": epoch, "generation": ticket.Attempt}}
	if issue(proxyObject{"operation": "retire", "owner": owner}, nil)["removed"] != true {
		t.Fatal("allocation after journal failure not retired")
	}
	if _, err := c.runtime.GetInfo(ctx, id); !sdk.IsNotFound(err) {
		t.Fatalf("expected confirmed absence, got %v", err)
	}
}

func TestProxyNativeAllocationWithoutJournal(t *testing.T) {
	ctx, c, ticket, create, issue := nativeProxyFixture(t, nil)
	useVolumeMountBasePath(t, t.TempDir())
	ticket.Attempt = uuid.NewString()
	epoch := uuid.NewString()
	create.SkipStart = boolPtr(true)
	launch := &v2Launch{owner: checkpoint.ProxyBoot{Box: ticket.Box, Runner: ticket.Runner, Attempt: ticket.Attempt, Epoch: epoch}}
	id, _, err := c.Create(context.WithValue(ctx, v2LaunchKey{}, launch), *create)
	if err != nil {
		t.Fatal(err)
	}
	// Simulate loss of the independent journal between allocation and claim.
	files, err := filepath.Glob(filepath.Join(c.checkpointOperations().Root, "*.boot"))
	if err != nil || len(files) != 1 {
		t.Fatalf("expected one boot record, got %v: %v", files, err)
	}
	if err := os.Remove(files[0]); err != nil {
		t.Fatal(err)
	}
	c.forgetBox(ticket.Box)
	owner := proxyObject{"runner": ticket.Runner, "organization": ticket.Organization, "attempt": ticket.Attempt,
		"gate": proxyObject{"epoch": epoch, "generation": ticket.Attempt}}
	retire := proxyObject{"operation": "retire", "owner": owner}
	raw, _ := json.Marshal(retire)
	other := *ticket
	other.Runner = uuid.NewString()
	owner["runner"] = other.Runner
	foreign, _ := json.Marshal(retire)
	if _, err = c.RunProxy(ctx, other, foreign, nil, nil); err == nil {
		t.Fatal("another runner retired this allocation")
	}
	owner["runner"] = ticket.Runner
	if issue(retire, nil)["removed"] != true {
		t.Fatal("unclaimed disk not retired")
	}
	if _, err = c.runtime.GetInfo(ctx, id); err == nil {
		t.Fatal("retired disk still present")
	}
	replacement, _, err := c.Create(ctx, *create)
	if err != nil {
		t.Fatal(err)
	}
	_, _ = c.RunProxy(ctx, *ticket, raw, nil, nil)
	if _, err = c.runtime.GetInfo(ctx, replacement); err != nil {
		t.Fatal("retirement replay removed a replacement")
	}
}

func TestProxyNativeDisabledDirect(t *testing.T) {
	ctx, c, ticket, create, _ := nativeProxyFixture(t, nil)
	create.OutboundEnabled = boolPtr(false)
	if _, _, err := c.Create(DirectV2(ctx), *create); err != nil {
		t.Fatal(err)
	}
	if err := c.Stop(ctx, ticket.Box, false); err != nil {
		t.Fatal(err)
	}
	if _, err := c.Start(DirectV2(ctx), ticket.Box, dto.StartBoxOptions{}); err != nil {
		t.Fatal(err)
	}
	if _, err := c.ProxyProof(ctx, ticket.Box); err == nil {
		t.Fatal("disabled networking exposed a managed proxy route")
	}
}

func TestProxyNativeReplayRunningDirect(t *testing.T) {
	ctx, c, ticket, create, issue := nativeProxyFixture(t, nil)
	if _, _, err := c.Create(DirectV2(ctx), *create); err != nil {
		t.Fatal(err)
	}
	ticket.Attempt = uuid.NewString()
	live := issue(proxyObject{"operation": "inspect"}, nil)
	c.forgetBox(ticket.Box)
	if _, err := c.Start(DirectV2(ctx), ticket.Box, dto.StartBoxOptions{}); err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(live, issue(proxyObject{"operation": "inspect"}, nil)) {
		t.Fatal("direct replay changed the original run")
	}
}

func TestProxyNativeAbortUndeliveredFirstBind(t *testing.T) {
	ctx, c, ticket, create, issue := nativeProxyFixture(t, nil)
	if _, _, err := c.Create(DirectV2(ctx), *create); err != nil {
		t.Fatal(err)
	}
	ticket.Attempt = uuid.NewString()
	live := issue(proxyObject{"operation": "inspect"}, nil)
	gate := live["recovery_gate"].(proxyObject)
	owner := proxyObject{"runner": ticket.Runner, "organization": ticket.Organization, "attempt": ticket.Attempt,
		"binding": proxyObject{"epoch": gate["epoch"], "registration_id": uuid.NewString()}, "udp": "blocked",
		"gate": proxyObject{"epoch": gate["epoch"], "generation": gate["generation"]}}
	abort := proxyObject{"operation": "abort_update", "owner": owner, "previous": live["attempt"],
		"expected": live["policy"], "predecessor": nil}
	if err := c.Stop(ctx, ticket.Box, false); err != nil {
		t.Fatal(err)
	}
	for range 2 {
		if issue(abort, nil)["outcome"] != "aborted" {
			t.Fatal("stopped direct predecessor was not recognized")
		}
	}
}

func TestProxyNativeRetireBeforeAllocation(t *testing.T) {
	ctx, c, ticket, _, issue := nativeProxyFixture(t, nil)
	useVolumeMountBasePath(t, t.TempDir())
	ticket.Attempt = uuid.NewString()
	owner := proxyObject{"runner": ticket.Runner, "organization": ticket.Organization, "attempt": ticket.Attempt,
		"gate": proxyObject{"epoch": uuid.NewString(), "generation": ticket.Attempt}}
	retire := proxyObject{"operation": "retire", "owner": owner}
	raw, _ := json.Marshal(retire)
	dir := getVolumeMountRecordDir()
	if err := os.MkdirAll(dir, 0700); err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(dir, ticket.Box+".json")
	for _, data := range []string{`{"paths":["/mounted"]}`, `{"boxId":"foreign"}`, "{invalid"} {
		if err := os.WriteFile(path, []byte(data), 0600); err != nil {
			t.Fatal(err)
		}
		if _, err := c.RunProxy(ctx, *ticket, raw, nil, nil); err == nil {
			t.Fatal("uncertain mount ownership allowed retirement")
		}
	}
	if err := os.Remove(path); err != nil {
		t.Fatal(err)
	}
	for range 2 {
		if proof := issue(retire, nil); proof["removed"] != true || proof["volumes_removed"] != true {
			t.Fatal("missing cleanup proof for lost grant")
		}
	}
}

func TestProxyNativeRestartAfterLostAcknowledgement(t *testing.T) {
	checkProxyRestart(t, "stop")
}

func TestProxyNativeRestartAfterVerifiedExit(t *testing.T) {
	checkProxyRestart(t, "verify_exit")
}

func TestProxyNativeRestartAfterUndeliveredUpdate(t *testing.T) {
	checkProxyRestart(t, "abort_update")
}

func TestProxyNativeRestartWithFilestore(t *testing.T) {
	checkProxyRestart(t, "filestore")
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

func checkProxyRestart(t *testing.T, scenario string) {
	t.Helper()
	withVolume := scenario == "filestore"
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
		if scenario == "abort_update" && round == 0 {
			// The update grant was also lost. Its abort is the only exit proof.
			if err := bx.Stop(ctx); err != nil {
				t.Fatal(err)
			}
			previous = ticket.Attempt
			ticket.Attempt = uuid.NewString()
			next := object{"runner": ticket.Runner, "organization": ticket.Organization,
				"attempt": ticket.Attempt, "gate": gate, "binding": nil, "udp": nil}
			abort := object{"operation": "abort_update", "owner": next, "previous": previous,
				"predecessor": owner, "expected": opened["policy"]}
			if issue(abort, nil)["outcome"] != "aborted" {
				t.Fatal("missing abort proof")
			}
			create = nil
			continue
		}
		check := object{"operation": "verify_exit", "owner": owner}
		rawCheck, _ := json.Marshal(check)
		if _, err := c.RunProxy(ctx, *ticket, rawCheck, nil, nil); err == nil {
			t.Fatal("a stale report proved exit of a live Box")
		}
		if live := issue(object{"operation": "inspect"}, nil); live["attempt"] != ticket.Attempt {
			t.Fatal("exit verification interrupted a live boot")
		}
		var stopped object
		if scenario == "verify_exit" && round == 0 {
			// Stop the guest without delivering a proxy stop command.
			if err := bx.Stop(ctx); err != nil {
				t.Fatal(err)
			}
			stopped = issue(check, nil)
			if stopped["outcome"] != "exited" {
				t.Fatal("missing exit proof")
			}
		} else {
			stopped = issue(object{"operation": "stop", "owner": owner}, nil)
			if stopped["outcome"] != "stopped" {
				t.Fatal("missing stop proof")
			}
		}
		if issue(check, nil)["outcome"] != "exited" {
			t.Fatal("missing independent exit proof")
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
	checkProxyAbort(t, false)
}

func TestProxyNativeAbortUndeliveredBoundUpdate(t *testing.T) {
	for _, udp := range []string{"blocked", "proxy"} {
		t.Run(udp, func(t *testing.T) {
			ctx, c, ticket, create, issue := nativeProxyFixture(t, nil)
			if _, _, err := c.Create(DirectV2(ctx), *create); err != nil {
				t.Fatal(err)
			}
			ticket.Attempt = uuid.NewString()
			live := issue(proxyObject{"operation": "inspect"}, nil)
			initial := live["recovery_gate"].(proxyObject)
			gate := proxyObject{"epoch": initial["epoch"], "generation": initial["generation"]}
			binding := proxyObject{"epoch": gate["epoch"], "registration_id": uuid.NewString()}
			old := proxyObject{"runner": ticket.Runner, "organization": ticket.Organization,
				"attempt": ticket.Attempt, "binding": binding, "udp": udp, "gate": gate}
			route := proxyObject{"binding": binding, "scheme": "https", "host": "proxy.example.org",
				"port": 443, "doh_url": "https://dns.google/dns-query", "doh_address": "8.8.8.8:443"}
			policy := proxyObject{"mode": "enabled", "allow_net": []string{"example.org:443"}, "udp": udp}
			installed := issue(proxyObject{"operation": "apply", "owner": old, "previous": live["attempt"],
				"expected": live["policy"], "policy": policy, "route": route}, nil)
			if udp == "proxy" {
				relay := installed["proxy_udp"].(proxyObject)
				issue(proxyObject{"operation": "gate", "action": "release_udp", "owner": old,
					"relay": proxyObject{"epoch": relay["epoch"], "generation": relay["generation"]}}, nil)
			}
			if err := c.Stop(ctx, ticket.Box, false); err != nil {
				t.Fatal(err)
			}
			ticket.Attempt = uuid.NewString()
			next := proxyObject{"runner": ticket.Runner, "organization": ticket.Organization,
				"attempt": ticket.Attempt, "gate": gate, "binding": nil, "udp": nil}
			abort := proxyObject{"operation": "abort_update", "owner": next, "previous": installed["attempt"],
				"predecessor": old, "expected": proxyObject{"mode": "enabled", "allow_net": []string{}, "udp": udp}}
			raw, _ := json.Marshal(abort)
			if _, err := c.RunProxy(ctx, *ticket, raw, nil, nil); err == nil {
				t.Fatal("accepted another policy for the stopped predecessor")
			}
			abort["expected"] = installed["policy"]
			for range 2 {
				proof := issue(abort, nil)
				if proof["outcome"] != "aborted" || !reflect.DeepEqual(proof["predecessor"], old) {
					t.Fatal("missing predecessor proof")
				}
			}
		})
	}
}

func TestProxyNativeAbortAfterFailedExit(t *testing.T) {
	checkProxyAbort(t, true)
}

func checkProxyAbort(t *testing.T, failed bool) {
	t.Helper()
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
	if failed {
		if err := c.Stop(ctx, ticket.Box, false); err != nil {
			t.Fatal(err)
		}
		// Simulate crash recovery after a real stop, keeping the exact native pin.
		query := `UPDATE box_state SET status='failed', json=json_set(json,'$.status','failed')
			WHERE pid IS NULL AND json_extract(json,'$.protected_boot') IS NOT NULL; SELECT changes();`
		out, err := exec.Command("sqlite3", filepath.Join(c.homeDir, "db", "boxlite.db"), query).CombinedOutput()
		if err != nil || strings.TrimSpace(string(out)) != "1" {
			t.Fatalf("could not model exited shim: %s %v", out, err)
		}
	}
	for range 2 {
		result := issue(abort, nil)
		if result["outcome"] != "aborted" || !reflect.DeepEqual(result["owner"], owner) {
			t.Fatalf("invalid abort receipt: %v", result)
		}
	}
	if _, err := c.ProxyProof(ctx, ticket.Box); err == nil {
		t.Fatal("unconfirmed route survived revocation")
	}
	if failed {
		return
	}
	// A new direct boot of the same disk must not inherit the abort receipt.
	c.forgetBox(ticket.Box)
	if _, err := c.Start(DirectV2(ctx), ticket.Box, dto.StartBoxOptions{}); err != nil {
		t.Fatal(err)
	}
	restarted := issue(object{"operation": "inspect"}, nil)
	if err := c.Stop(ctx, ticket.Box, false); err != nil {
		t.Fatal(err)
	}
	raw, _ := json.Marshal(abort)
	if _, err := c.RunProxy(ctx, *ticket, raw, nil, nil); err == nil {
		t.Error("previous boot retained its abort authority")
	}
	next := restarted["recovery_gate"].(object)
	ticket.Attempt = uuid.NewString()
	owner["attempt"] = ticket.Attempt
	owner["gate"] = object{"epoch": next["epoch"], "generation": next["generation"]}
	binding["epoch"] = next["epoch"]
	abort["previous"], abort["expected"] = restarted["attempt"], restarted["policy"]
	for range 2 {
		if issue(abort, nil)["outcome"] != "aborted" {
			t.Fatal("new boot could not prove its undelivered bind")
		}
	}
}

func TestProxyNativeBindAndRelease(t *testing.T) {
	checkProxyRelease(t, "settle")
}

func TestProxyNativeExitAfterRelease(t *testing.T) {
	checkProxyRelease(t, "exit")
}

func TestProxyNativeLatePutAfterRelease(t *testing.T) {
	for _, scenario := range []string{"exit after PUT", "stop during retry"} {
		t.Run(scenario, func(t *testing.T) { checkProxyRelease(t, scenario) })
	}
}

func checkProxyRelease(t *testing.T, scenario string) {
	t.Helper()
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
			previous := live["attempt"]
			live = issue(object{"operation": "gate", "action": "settle_unbind", "owner": owner}, nil)
			if live["binding"] != nil || live["recovery_gate"].(object)["unbind_pending"] != false {
				t.Fatal("did not settle unbind")
			}
			abort := object{"operation": "abort_update", "owner": owner, "previous": previous,
				"predecessor": nil, "expected": direct}
			// Lose this acknowledgement and deliver an old direct PUT first.
			if scenario != "exit" {
				late := sdk.OutboundNetworkSpec{Mode: sdk.NetworkModeEnabled, DenyNet: []string{"1.1.1.1:443"}}
				if err := c.SetOutboundNetwork(ctx, ticket.Box, late); err != nil {
					t.Fatal(err)
				}
			}
			if scenario != "settle" {
				if scenario != "stop during retry" {
					if err := c.Stop(ctx, ticket.Box, false); err != nil {
						t.Fatal(err)
					}
					c.forgetBox(ticket.Box)
				}
				for _, key := range []string{"expected", "attempt", "gate"} {
					original := owner[key]
					switch key {
					case "attempt":
						ticket.Attempt = uuid.NewString()
						owner[key] = ticket.Attempt
					case "gate":
						owner[key] = object{"epoch": uuid.NewString(), "generation": gate["generation"]}
					case "expected":
						abort[key] = object{"mode": "enabled", "allow_net": []string{"invalid.example.org"}}
					}
					raw, _ := json.Marshal(abort)
					if _, err := c.RunProxy(ctx, *ticket, raw, nil, nil); err == nil {
						t.Fatalf("accepted changed %s", key)
					}
					if key == "expected" {
						abort[key] = direct
					} else {
						owner[key] = original
					}
					ticket.Attempt = owner["attempt"].(string)
				}
				if scenario == "stop during retry" {
					if !reflect.DeepEqual(issue(abort, nil)["policy"], direct) {
						t.Fatal("stop retry returned stale direct rules")
					}
					return
				}
				for range 2 {
					if issue(abort, nil)["outcome"] != "aborted" {
						t.Fatal("missing settled release proof")
					}
				}
				if _, err := c.Start(DirectV2(ctx), ticket.Box, dto.StartBoxOptions{}); err != nil {
					t.Fatal(err)
				}
				if !reflect.DeepEqual(issue(object{"operation": "inspect"}, nil)["policy"], direct) {
					t.Fatal("restart used stale direct rules")
				}
				return
			}
			changed := issue(object{"operation": "inspect"}, nil)
			if reflect.DeepEqual(changed["policy"], direct) {
				t.Fatal("late PUT did not change the policy")
			}
			retry := object{"operation": "gate", "action": "settle_unbind", "owner": owner, "policy": direct}
			owner["gate"] = object{"epoch": uuid.NewString(), "generation": gate["generation"]}
			issue(retry, nil)
			if !reflect.DeepEqual(issue(object{"operation": "inspect"}, nil)["policy"], changed["policy"]) {
				t.Fatal("another boot changed direct rules")
			}
			owner["gate"] = gate
			issue(retry, nil)
			if !reflect.DeepEqual(issue(object{"operation": "inspect"}, nil)["policy"], direct) {
				t.Fatal("lost unbind reply left stale direct rules")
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
