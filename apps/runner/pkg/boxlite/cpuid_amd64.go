// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

//go:build amd64

package boxlite

import (
	"encoding/binary"
	"runtime"
)

// cpuidCount executes CPUID with EAX=eax and ECX=ecx.
func cpuidCount(eax, ecx uint32) (a, b, c, d uint32)

func detectHostCPUIdentity() HostCPUIdentity {
	maxBasic, vendorEBX, vendorECX, vendorEDX := cpuidCount(0, 0)
	if maxBasic < 1 {
		return HostCPUIdentity{}
	}

	leaf1EAX, _, leaf1ECX, leaf1EDX := cpuidCount(1, 0)

	var leaf70EBX, leaf70ECX, leaf70EDX uint32
	if maxBasic >= 7 {
		_, leaf70EBX, leaf70ECX, leaf70EDX = cpuidCount(7, 0)
	}

	var leaf0D0EAX, leaf0D0ECX, leaf0D0EDX uint32
	if maxBasic >= 0x0d {
		leaf0D0EAX, _, leaf0D0ECX, leaf0D0EDX = cpuidCount(0x0d, 0)
	}

	maxExt, _, _, _ := cpuidCount(0x80000000, 0)

	var leafExt1ECX, leafExt1EDX uint32
	if maxExt >= 0x80000001 {
		_, _, leafExt1ECX, leafExt1EDX = cpuidCount(0x80000001, 0)
	}

	var brandRaw string
	if maxExt >= 0x80000004 {
		var buf [48]byte
		for i := uint32(0); i < 3; i++ {
			a, b, c, d := cpuidCount(0x80000002+i, 0)
			off := i * 16
			binary.LittleEndian.PutUint32(buf[off:off+4], a)
			binary.LittleEndian.PutUint32(buf[off+4:off+8], b)
			binary.LittleEndian.PutUint32(buf[off+8:off+12], c)
			binary.LittleEndian.PutUint32(buf[off+12:off+16], d)
		}
		brandRaw = string(buf[:])
	}

	if runtime.GOOS == "linux" && normalizeCPUModel(brandRaw) == "" {
		if model := readLinuxCPUInfoModelName(); model != "" {
			brandRaw = model
		}
	}

	return buildX8664CPUIdentity(x86RawCPUID{
		vendorEBX:   vendorEBX,
		vendorEDX:   vendorEDX,
		vendorECX:   vendorECX,
		leaf1EAX:    leaf1EAX,
		leaf1ECX:    leaf1ECX,
		leaf1EDX:    leaf1EDX,
		leaf70EBX:   leaf70EBX,
		leaf70ECX:   leaf70ECX,
		leaf70EDX:   leaf70EDX,
		leafExt1ECX: leafExt1ECX,
		leafExt1EDX: leafExt1EDX,
		leaf0D0EAX:  leaf0D0EAX,
		leaf0D0ECX:  leaf0D0ECX,
		leaf0D0EDX:  leaf0D0EDX,
		brandRaw:    brandRaw,
	})
}
