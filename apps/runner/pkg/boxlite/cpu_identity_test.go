// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"runtime"
	"strings"
	"testing"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
)

func intelXeon8375CVector() x86RawCPUID {
	return x86RawCPUID{
		// "GenuineIntel"
		vendorEBX: 0x756e6547,
		vendorEDX: 0x49656e69,
		vendorECX: 0x6c65746e,
		// family=6, model=106 (0x6a), stepping=6
		leaf1EAX:    0x000606a6,
		leaf1ECX:    0xfefa3203, // HYPERVISOR bit 31 set
		leaf1EDX:    0x1f8bfbff, // HTT bit 28 set
		leaf70EBX:   0xd39f6ffb,
		leaf70ECX:   0x41a05f4e,
		leaf70EDX:   0xbc000410,
		leafExt1ECX: 0x00000121,
		leafExt1EDX: 0x2c100800,
		leaf0D0EAX:  0x000000e7,
		leaf0D0ECX:  0x00000a80,
		leaf0D0EDX:  0x00000000,
		brandRaw:    "Intel(R) Xeon(R) Platinum 8375C CPU @ 2.90GHz\x00\x00\x00",
	}
}

func amdEPYC9654Vector() x86RawCPUID {
	return x86RawCPUID{
		// "AuthenticAMD"
		vendorEBX: 0x68747541,
		vendorEDX: 0x69746e65,
		vendorECX: 0x444d4163,
		// family=25 (0xf+0xa), model=17 (0x11), stepping=1
		leaf1EAX:    0x00a10f11,
		leaf1ECX:    0x7ed8320b,
		leaf1EDX:    0x178bfbff, // HTT bit 28 set
		leaf70EBX:   0xf1bf97a9,
		leaf70ECX:   0x00405fce,
		leaf70EDX:   0x00000010,
		leafExt1ECX: 0x75c237ff,
		leafExt1EDX: 0x2fd3fbff,
		leaf0D0EAX:  0x000002e7,
		leaf0D0ECX:  0x00000988,
		leaf0D0EDX:  0x00000001, // non-zero edx locks eax:edx:ecx order
		brandRaw:    "AMD EPYC 9654 96-Core Processor",
	}
}

func TestBuildX8664CPUIdentityGoldenVectors(t *testing.T) {
	intel := buildX8664CPUIdentity(intelXeon8375CVector())
	if intel.Model != "Intel(R) Xeon(R) Platinum 8375C CPU @ 2.90GHz" {
		t.Fatalf("intel model = %q", intel.Model)
	}
	if intel.Fingerprint != "v1:x86_64:GenuineIntel:f6m106s6:3ab310024e7909bf" {
		t.Fatalf("intel fingerprint = %q, want v1:x86_64:GenuineIntel:f6m106s6:3ab310024e7909bf", intel.Fingerprint)
	}

	amd := buildX8664CPUIdentity(amdEPYC9654Vector())
	if amd.Model != "AMD EPYC 9654 96-Core Processor" {
		t.Fatalf("amd model = %q", amd.Model)
	}
	if amd.Fingerprint != "v1:x86_64:AuthenticAMD:f25m17s1:c8d39cce9ec4bff9" {
		t.Fatalf("amd fingerprint = %q, want v1:x86_64:AuthenticAMD:f25m17s1:c8d39cce9ec4bff9", amd.Fingerprint)
	}
}

func TestBuildX8664CPUIdentityMasksHypervisorAndHTT(t *testing.T) {
	base := intelXeon8375CVector()
	baseID := buildX8664CPUIdentity(base)

	toggled := base
	toggled.leaf1ECX ^= 1 << 31
	toggled.leaf1EDX ^= 1 << 28
	toggledID := buildX8664CPUIdentity(toggled)

	if baseID != toggledID {
		t.Fatalf("masking changed identity: base=%+v toggled=%+v", baseID, toggledID)
	}
}

func TestBuildX8664CPUIdentitySensitiveToFeaturesAndXSAVE(t *testing.T) {
	base := amdEPYC9654Vector()
	baseFP := buildX8664CPUIdentity(base).Fingerprint

	cases := []struct {
		name   string
		mutate func(*x86RawCPUID)
	}{
		{"leaf7_0_ebx", func(v *x86RawCPUID) { v.leaf70EBX ^= 1 }},
		{"leaf0d_0_ecx", func(v *x86RawCPUID) { v.leaf0D0ECX ^= 1 }},
		{"leaf0d_0_edx", func(v *x86RawCPUID) { v.leaf0D0EDX ^= 1 }},
		{"leaf_ext1_ecx", func(v *x86RawCPUID) { v.leafExt1ECX ^= 1 }},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			mut := base
			tc.mutate(&mut)
			got := buildX8664CPUIdentity(mut).Fingerprint
			if got == baseFP {
				t.Fatalf("%s mutation did not change fingerprint %q", tc.name, baseFP)
			}
		})
	}
}

func TestNormalizeCPUModel(t *testing.T) {
	if got := normalizeCPUModel("  \x00Intel(R)\t\nXeon\x7f\r  8375C\x00 "); got != "Intel(R) Xeon 8375C" {
		t.Fatalf("collapsed = %q", got)
	}
	if got := normalizeCPUModel(""); got != "" {
		t.Fatalf("empty = %q", got)
	}
	if got := normalizeCPUModel(" \x00\t\n\x1f\x7f "); got != "" {
		t.Fatalf("control-only = %q", got)
	}
	// Non-ASCII whitespace (NBSP) is not treated as ASCII whitespace by Rust's split_ascii_whitespace.
	if got := normalizeCPUModel("CPU\u00a0Model"); got != "CPU\u00a0Model" {
		t.Fatalf("nbsp = %q, want %q", got, "CPU\u00a0Model")
	}

	// 127 * 2-byte UTF-8 chars + 1 ASCII byte = 255 bytes (exact limit).
	exact255 := strings.Repeat("é", 127) + "a"
	if got := normalizeCPUModel(exact255); len(got) != 255 {
		t.Fatalf("exact255 len = %d, want 255", len(got))
	}

	// 128 * 2-byte UTF-8 chars = 256 bytes -> truncate to 254 bytes on char boundary.
	overUTF8 := strings.Repeat("é", 128)
	truncated := normalizeCPUModel(overUTF8)
	if len(truncated) != 254 || truncated != strings.Repeat("é", 127) {
		t.Fatalf("overUTF8 = len %d (%q)", len(truncated), truncated)
	}

	// Trailing space exposed by truncation is trimmed.
	spaceAt255 := strings.Repeat("a", 254) + " x"
	truncatedSpace := normalizeCPUModel(spaceAt255)
	if len(truncatedSpace) != 254 || strings.HasSuffix(truncatedSpace, " ") {
		t.Fatalf("spaceAt255 = len %d (%q)", len(truncatedSpace), truncatedSpace)
	}
}

func TestBuildX8664CPUIdentityRejectsInvalidInputs(t *testing.T) {
	cases := []struct {
		name   string
		mutate func(*x86RawCPUID)
	}{
		{"empty brand", func(v *x86RawCPUID) { v.brandRaw = " \x00\t " }},
		{"empty vendor", func(v *x86RawCPUID) { v.vendorEBX, v.vendorEDX, v.vendorECX = 0x20202020, 0x20202020, 0x20202020 }},
		{"nul vendor", func(v *x86RawCPUID) { v.vendorECX = 0x0065746e }},
		{"internal space vendor", func(v *x86RawCPUID) { v.vendorEDX = 0x49652069 }},
		{"non-ascii vendor", func(v *x86RawCPUID) { v.vendorEBX = 0x806e6547 }},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			v := intelXeon8375CVector()
			tc.mutate(&v)
			if got := buildX8664CPUIdentity(v); got.Valid() || got != (HostCPUIdentity{}) {
				t.Fatalf("%s = %+v, want zero value", tc.name, got)
			}
		})
	}
}

func TestBuildGenericCPUIdentity(t *testing.T) {
	if got := buildGenericCPUIdentity("arm64", "Apple", "  \x00\t ", []string{"aes"}); got != (HostCPUIdentity{}) {
		t.Fatalf("empty model = %+v, want zero value", got)
	}

	first := buildGenericCPUIdentity("arm64", "Apple Inc.", "Apple M4", []string{"NEON", "aes", "neon", " "})
	second := buildGenericCPUIdentity("arm64", "Apple Inc.", "Apple M4", []string{"aes", "neon"})
	if !first.Valid() {
		t.Fatalf("expected valid generic identity, got %+v", first)
	}
	if first != second {
		t.Fatalf("feature ordering/dedup changed identity: %+v != %+v", first, second)
	}
	if !strings.HasPrefix(first.Fingerprint, "v1:arm64:Apple_Inc.:") {
		t.Fatalf("unexpected fingerprint format: %q", first.Fingerprint)
	}

	different := buildGenericCPUIdentity("arm64", "Apple Inc.", "Apple M4", []string{"aes"})
	if different.Fingerprint == first.Fingerprint {
		t.Fatalf("removing a feature did not change fingerprint %q", first.Fingerprint)
	}
}

func TestParseLinuxCPUInfoModelName(t *testing.T) {
	content := "processor\t: 0\nvendor_id\t: GenuineIntel\nmodel name\t: Intel(R) Xeon(R) Platinum 8375C CPU @ 2.90GHz\r\n"
	if got := parseLinuxCPUInfoModelName(content); got != "Intel(R) Xeon(R) Platinum 8375C CPU @ 2.90GHz" {
		t.Fatalf("got %q", got)
	}
	if got := parseLinuxCPUInfoModelName("processor\t: 0\nmodel\t: 1\n"); got != "" {
		t.Fatalf("unexpected fallback match: %q", got)
	}
}

func TestDetectHostCPUIdentityIsDeterministic(t *testing.T) {
	first := DetectHostCPUIdentity()
	second := DetectHostCPUIdentity()
	if (first.Model != "") != (first.Fingerprint != "") {
		t.Fatalf("DetectHostCPUIdentity returned partially populated identity: %+v", first)
	}
	if runtime.GOARCH == "amd64" {
		if !first.Valid() {
			t.Fatalf("DetectHostCPUIdentity returned incomplete identity on amd64: %+v", first)
		}
	} else if (first != HostCPUIdentity{}) && !first.Valid() {
		t.Fatalf("DetectHostCPUIdentity returned invalid non-zero identity: %+v", first)
	}
	if first != second {
		t.Fatalf("DetectHostCPUIdentity is not deterministic: %+v != %+v", first, second)
	}
}

func TestMemoryCheckpointAvailableMatrix(t *testing.T) {
	validCPU := HostCPUIdentity{
		Model:       "Intel(R) Xeon(R) Platinum 8375C CPU @ 2.90GHz",
		Fingerprint: "v1:x86_64:GenuineIntel:f6m106s6:3ab310024e7909bf",
	}
	for _, tc := range []struct {
		name  string
		goos  string
		arch  string
		cpu   HostCPUIdentity
		wants bool
	}{
		{"linux amd64 valid", "linux", "amd64", validCPU, true},
		{"darwin denied", "darwin", "amd64", validCPU, false},
		{"arm64 denied", "linux", "arm64", validCPU, false},
		{"missing model denied", "linux", "amd64", HostCPUIdentity{Fingerprint: validCPU.Fingerprint}, false},
		{"missing fingerprint denied", "linux", "amd64", HostCPUIdentity{Model: validCPU.Model}, false},
		{"empty cpu denied", "linux", "amd64", HostCPUIdentity{}, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			if got := memoryCheckpointAvailable(tc.goos, tc.arch, tc.cpu); got != tc.wants {
				t.Fatalf("got %t, want %t", got, tc.wants)
			}
		})
	}

	if (&Client{}).MemoryCheckpointEnabled() {
		t.Fatal("zero-value Client must not advertise memory checkpoint support")
	}
	if got := (&Client{}).HostCPUIdentity(); got != (HostCPUIdentity{}) {
		t.Fatalf("zero-value Client HostCPUIdentity = %+v, want zero", got)
	}
}

func TestClientMemoryCheckpointEnabled(t *testing.T) {
	validCPU := HostCPUIdentity{
		Model:       "Intel(R) Xeon(R) Platinum 8375C CPU @ 2.90GHz",
		Fingerprint: "v1:x86_64:GenuineIntel:f6m106s6:3ab310024e7909bf",
	}
	wantHostSupported := runtime.GOOS == "linux" && runtime.GOARCH == "amd64"

	for _, tc := range []struct {
		name       string
		vmm        boxlite.Vmm
		kernelPath string
		cpu        HostCPUIdentity
		wantsLinux bool
	}{
		{"unset vmm with kernel and valid cpu", "", "/boot/vmlinux", validCPU, true},
		{"unset vmm with empty kernel", "", "", validCPU, false},
		{"libkrun with kernel and valid cpu", boxlite.VmmLibkrun, "/boot/vmlinux", validCPU, true},
		{"native with kernel and valid cpu", boxlite.VmmNative, "/boot/vmlinux", validCPU, true},
		{"native with empty kernel", boxlite.VmmNative, "", validCPU, true},
		{"native with whitespace kernel", boxlite.VmmNative, "   \t ", validCPU, true},
		{"libkrun with empty kernel", boxlite.VmmLibkrun, "", validCPU, false},
		{"native with empty cpu", boxlite.VmmNative, "", HostCPUIdentity{}, false},
		{"native with missing cpu model", boxlite.VmmNative, "", HostCPUIdentity{Fingerprint: validCPU.Fingerprint}, false},
		{"native with missing cpu fingerprint", boxlite.VmmNative, "", HostCPUIdentity{Model: validCPU.Model}, false},
		{"kernel with empty cpu", boxlite.VmmNative, "/boot/vmlinux", HostCPUIdentity{}, false},
		{"kernel with missing cpu model", boxlite.VmmNative, "/boot/vmlinux", HostCPUIdentity{Fingerprint: validCPU.Fingerprint}, false},
		{"kernel with missing cpu fingerprint", boxlite.VmmNative, "/boot/vmlinux", HostCPUIdentity{Model: validCPU.Model}, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			if got := memoryCheckpointEnabled("linux", "amd64", tc.vmm, tc.kernelPath, tc.cpu); got != tc.wantsLinux {
				t.Fatalf("memoryCheckpointEnabled(linux, amd64) = %t, want %t", got, tc.wantsLinux)
			}
			c := &Client{vmm: tc.vmm, kernelPath: tc.kernelPath, hostCPU: tc.cpu}
			wantHost := tc.wantsLinux && wantHostSupported
			if got := c.MemoryCheckpointEnabled(); got != wantHost {
				t.Fatalf("MemoryCheckpointEnabled() = %t, want %t", got, wantHost)
			}
		})
	}
}
