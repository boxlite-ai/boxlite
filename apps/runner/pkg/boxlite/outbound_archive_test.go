// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"archive/tar"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/boxlite-ai/runner/pkg/api/dto"
)

func TestDiskPolicyReadsArchiveBeforeImport(t *testing.T) {
	const manifest = `{"format":"disk","format_version":8,"box_options":{"network":{"Enabled":{"allow_net":[]}},"deny_net":["blocked.org"]}}`
	p := &dto.OutboundNetworkPolicy{Mode: "enabled", AllowNet: []string{}, DenyNet: []string{"blocked.org"}}
	dir := t.TempDir()
	path := filepath.Join(dir, "disk.boxlite")
	for _, candidate := range []string{dir, path} {
		if ValidateDiskPolicy(candidate, p) == nil {
			t.Fatal("accepted missing or non-regular archive")
		}
	}
	for _, content := range []string{"", "truncated"} {
		if err := os.WriteFile(path, []byte(content), 0600); err != nil {
			t.Fatal(err)
		}
		if ValidateDiskPolicy(path, p) == nil {
			t.Fatal("accepted truncated disk")
		}
	}
	file, err := os.Create(path)
	if err != nil {
		t.Fatal(err)
	}
	w := tar.NewWriter(file)
	if err := w.WriteHeader(&tar.Header{Name: "manifest.json", Size: int64(len(manifest)), Mode: 0600}); err != nil {
		t.Fatal(err)
	}
	if _, err := w.Write([]byte(manifest)); err != nil {
		t.Fatal(err)
	}
	if err := w.Close(); err != nil {
		t.Fatal(err)
	}
	if err := file.Close(); err != nil {
		t.Fatal(err)
	}
	if err := ValidateDiskPolicy(path, p); err != nil {
		t.Fatal(err)
	}
	if err := ValidateDiskPolicy(path, &dto.OutboundNetworkPolicy{Mode: "enabled"}); err == nil {
		t.Fatal("accepted missing lists")
	}
	for _, bad := range []string{"{", `{"memory_checkpoint":{}}`, strings.Replace(manifest, "Enabled", "unknown", 1)} {
		if checkDiskPolicy([]byte(bad), p) == nil {
			t.Errorf("accepted %s", bad)
		}
	}
}

func TestHistoricalOutboundDisk(t *testing.T) {
	rules := make([]string, 11)
	for i := range rules {
		rules[i] = string(rune('a'+i)) + ".test"
	}
	rules[0] += ":443"
	encoded, _ := json.Marshal(rules)
	var policy dto.OutboundNetworkPolicy
	if err := json.Unmarshal([]byte(`{"mode":"enabled","unmarked":true,"allow_net":`+string(encoded)+`}`), &policy); err != nil {
		t.Fatal(err)
	}
	disk := []byte(`{"version":7,"box_options":{"network":{"Enabled":{"allow_net":` + string(encoded) + `}}}}`)
	if err := checkDiskPolicy(disk, &policy); err != nil {
		t.Fatal(err)
	}
	if err := checkDiskPolicy(disk, &dto.OutboundNetworkPolicy{Mode: "enabled", AllowNet: rules, DenyNet: []string{}}); err == nil {
		t.Fatal("reinterpreted unmarked port as extended")
	}
}

func TestDiskPolicyRequiresTaggedMatchingOptions(t *testing.T) {
	const original = `{"format":"disk","format_version":8,"box_options":{"network":{"Enabled":{"allow_net":["example.org:443"]}},"deny_net":[]}}`
	policy := &dto.OutboundNetworkPolicy{Mode: "enabled", AllowNet: []string{"example.org:443"}, DenyNet: []string{}}
	if err := checkDiskPolicy([]byte(original), policy); err != nil {
		t.Fatal(err)
	}
	if err := checkDiskPolicy([]byte(original), nil); err == nil {
		t.Fatal("ordinary job accepted tagged archive")
	}
	for _, bad := range []string{
		strings.Replace(original, `"format":"disk","format_version"`, `"version"`, 1),
		strings.Replace(original, `,"deny_net":[]`, "", 1),
		strings.Replace(original, "443", "80", 1),
		strings.Replace(original, "[]", `["other.example"]`, 1),
		strings.Replace(original, "[]", "null", 1),
		strings.Replace(original, `"disk"`, `"full"`, 1),
	} {
		if checkDiskPolicy([]byte(bad), policy) == nil {
			t.Fatalf("accepted %s", bad)
		}
	}
	for _, version := range []string{"1", "7"} {
		if err := checkDiskPolicy([]byte(`{"version":`+version+`}`), nil); err != nil {
			t.Fatal(err)
		}
	}
}

func TestRestorePolicyChecksEffectiveNetwork(t *testing.T) {
	const network = `"box_options":{"network":{"Enabled":{"allow_net":["example.org:443"]}}}`
	const disk = `{"version":7,` + network + `}`
	const memory = `{"format":"full","format_version":1,"memory_checkpoint":{"outbound_disabled":false},` + network + `}`
	enabled := &dto.OutboundNetworkPolicy{Mode: "enabled", AllowNet: []string{"example.org:443"}, Unmarked: true}
	disabled := &dto.OutboundNetworkPolicy{Mode: "disabled", AllowNet: []string{}, Unmarked: true}
	for _, manifest := range []string{disk, memory} {
		full := manifest == memory
		if err := checkImportPolicy([]byte(manifest), full, enabled); err != nil {
			t.Fatal(err)
		}
		if checkImportPolicy([]byte(manifest), full, disabled) == nil ||
			checkImportPolicy([]byte(strings.Replace(manifest, "443", "80", 1)), full, enabled) == nil {
			t.Fatal("accepted conflicting mode or allow list")
		}
		for _, marker := range []string{"null", "[]", `["a.test"]`} {
			bad := strings.Replace(manifest, `"network":`, `"deny_net":`+marker+`,"network":`, 1)
			if checkImportPolicy([]byte(bad), full, enabled) == nil || checkImportPolicy([]byte(bad), full, nil) == nil {
				t.Fatal("accepted invalid marker", bad)
			}
		}
	}
	blocked := []byte(strings.Replace(memory, "false", "true", 1))
	if checkImportPolicy(blocked, true, disabled) != nil || checkImportPolicy(blocked, true, enabled) == nil {
		t.Fatal("ignored runtime block")
	}
}
