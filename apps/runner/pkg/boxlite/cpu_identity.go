// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package boxlite

import (
	"crypto/sha256"
	"encoding/binary"
	"encoding/hex"
	"fmt"
	"os"
	"slices"
	"strings"
	"unicode/utf8"
)

const maxCPUModelBytes = 255

// HostCPUIdentity holds the normalized host CPU model string and its
// deterministic compatibility fingerprint.
type HostCPUIdentity struct {
	Model       string
	Fingerprint string
}

// Valid reports whether both model and fingerprint are populated.
func (h HostCPUIdentity) Valid() bool {
	return h.Model != "" && h.Fingerprint != ""
}

// DetectHostCPUIdentity returns the current host's normalized CPU model and
// fingerprint, or the zero value when unavailable.
func DetectHostCPUIdentity() HostCPUIdentity {
	return detectHostCPUIdentity()
}

// memoryCheckpointAvailable reports whether cloud full memory checkpoints are
// supported for the given VMM selection, target OS/arch, and host CPU identity.
func memoryCheckpointAvailable(vmm, goos, goarch string, cpu HostCPUIdentity) bool {
	return strings.EqualFold(strings.TrimSpace(vmm), "native") &&
		goos == "linux" &&
		goarch == "amd64" &&
		cpu.Valid()
}

// x86RawCPUID stores the raw x86_64 CPUID register values used to compute a
// v1 CPU compatibility fingerprint.
type x86RawCPUID struct {
	vendorEBX   uint32
	vendorEDX   uint32
	vendorECX   uint32
	leaf1EAX    uint32
	leaf1ECX    uint32
	leaf1EDX    uint32
	leaf70EBX   uint32
	leaf70ECX   uint32
	leaf70EDX   uint32
	leafExt1ECX uint32
	leafExt1EDX uint32
	leaf0D0EAX  uint32
	leaf0D0ECX  uint32
	leaf0D0EDX  uint32
	brandRaw    string
}

// normalizeCPUModel matches Rust's normalize_cpu_model: replace ASCII control
// characters (including NUL) with spaces, collapse ASCII whitespace to single
// spaces, return "" when empty, and truncate on a UTF-8 boundary to <=255
// bytes while trimming any exposed trailing spaces.
func normalizeCPUModel(raw string) string {
	var cleaned strings.Builder
	cleaned.Grow(len(raw))
	for _, r := range raw {
		if r < 0x20 || r == 0x7f {
			cleaned.WriteByte(' ')
		} else {
			cleaned.WriteRune(r)
		}
	}
	// After mapping ASCII controls to ' ', ' ' is the only ASCII whitespace.
	tokens := strings.FieldsFunc(cleaned.String(), func(r rune) bool {
		return r == ' '
	})
	if len(tokens) == 0 {
		return ""
	}
	joined := strings.Join(tokens, " ")
	if len(joined) <= maxCPUModelBytes {
		return joined
	}
	end := maxCPUModelBytes
	for end > 0 && !utf8.RuneStart(joined[end]) {
		end--
	}
	return strings.TrimRight(joined[:end], " ")
}

// buildX8664CPUIdentity computes the canonical v1 x86_64 CPU identity from raw
// CPUID leaves, matching src/boxlite/src/litebox/archive/cpu_identity.rs.
//
// Masks volatile topology/hypervisor bits (leaf 1 ECX bit 31 HYPERVISOR and
// EDX bit 28 HTT) and omits dynamic XSAVE size (leaf 0x0D EBX).
func buildX8664CPUIdentity(raw x86RawCPUID) HostCPUIdentity {
	var vendorBytes [12]byte
	binary.LittleEndian.PutUint32(vendorBytes[0:4], raw.vendorEBX)
	binary.LittleEndian.PutUint32(vendorBytes[4:8], raw.vendorEDX)
	binary.LittleEndian.PutUint32(vendorBytes[8:12], raw.vendorECX)

	for _, b := range vendorBytes {
		if b < 0x20 || b > 0x7e {
			return HostCPUIdentity{}
		}
	}
	vendor := strings.Trim(string(vendorBytes[:]), " ")
	if vendor == "" {
		return HostCPUIdentity{}
	}
	for i := 0; i < len(vendor); i++ {
		if vendor[i] < 0x21 || vendor[i] > 0x7e {
			return HostCPUIdentity{}
		}
	}

	model := normalizeCPUModel(raw.brandRaw)
	if model == "" {
		return HostCPUIdentity{}
	}

	baseFamily := (raw.leaf1EAX >> 8) & 0xf
	baseModel := (raw.leaf1EAX >> 4) & 0xf
	stepping := raw.leaf1EAX & 0xf
	extFamily := (raw.leaf1EAX >> 20) & 0xff
	extModel := (raw.leaf1EAX >> 16) & 0xf
	family := baseFamily
	if baseFamily == 0xf {
		family = baseFamily + extFamily
	}
	modelID := baseModel
	if baseFamily == 0x6 || baseFamily == 0xf {
		modelID = (extModel << 4) | baseModel
	}

	// Strip HYPERVISOR (ECX[31]) and HTT (EDX[28]) so host/guest flags stay stable.
	l1ECX := raw.leaf1ECX &^ (1 << 31)
	l1EDX := raw.leaf1EDX &^ (1 << 28)

	// Leaf 0x0D subleaf 0 orders registers as eax:edx:ecx (dynamic ebx omitted).
	canonical := fmt.Sprintf(
		"v1|x86_64|%s|f%dm%ds%d|l1=%08x:%08x|l7=%08x:%08x:%08x|le1=%08x:%08x|l0d=%08x:%08x:%08x",
		vendor, family, modelID, stepping,
		l1ECX, l1EDX,
		raw.leaf70EBX, raw.leaf70ECX, raw.leaf70EDX,
		raw.leafExt1ECX, raw.leafExt1EDX,
		raw.leaf0D0EAX, raw.leaf0D0EDX, raw.leaf0D0ECX,
	)
	digest := sha256.Sum256([]byte(canonical))
	hash16 := hex.EncodeToString(digest[:8])
	fingerprint := fmt.Sprintf("v1:x86_64:%s:f%dm%ds%d:%s", vendor, family, modelID, stepping, hash16)

	return HostCPUIdentity{
		Model:       model,
		Fingerprint: fingerprint,
	}
}

// buildGenericCPUIdentity computes a deterministic v1 CPU identity for
// non-x86_64 architectures from architecture, vendor, model, and feature flags.
func buildGenericCPUIdentity(goarch, rawVendor, rawModel string, features []string) HostCPUIdentity {
	model := normalizeCPUModel(rawModel)
	if model == "" {
		return HostCPUIdentity{}
	}
	vendor := normalizeCPUModel(rawVendor)
	if vendor == "" {
		vendor = "unknown"
	}
	vendorToken := strings.Map(func(r rune) rune {
		if r == ' ' || r == ':' || r == '|' {
			return '_'
		}
		return r
	}, vendor)

	normalizedFeatures := make([]string, 0, len(features))
	for _, f := range features {
		f = strings.ToLower(strings.TrimSpace(f))
		if f != "" {
			normalizedFeatures = append(normalizedFeatures, f)
		}
	}
	slices.Sort(normalizedFeatures)
	normalizedFeatures = slices.Compact(normalizedFeatures)

	canonical := fmt.Sprintf("v1|%s|%s|%s|%s", goarch, vendorToken, model, strings.Join(normalizedFeatures, ","))
	digest := sha256.Sum256([]byte(canonical))
	hash16 := hex.EncodeToString(digest[:8])
	return HostCPUIdentity{
		Model:       model,
		Fingerprint: fmt.Sprintf("v1:%s:%s:%s", goarch, vendorToken, hash16),
	}
}

func readLinuxCPUInfoModelName() string {
	contents, err := os.ReadFile("/proc/cpuinfo")
	if err != nil {
		return ""
	}
	return parseLinuxCPUInfoModelName(string(contents))
}

func parseLinuxCPUInfoModelName(contents string) string {
	for _, line := range strings.Split(contents, "\n") {
		line = strings.TrimSuffix(line, "\r")
		rest, ok := strings.CutPrefix(line, "model name")
		if !ok {
			continue
		}
		rest = strings.TrimLeft(rest, " \t")
		value, ok := strings.CutPrefix(rest, ":")
		if !ok {
			continue
		}
		if trimmed := strings.TrimSpace(value); trimmed != "" {
			return trimmed
		}
	}
	return ""
}
