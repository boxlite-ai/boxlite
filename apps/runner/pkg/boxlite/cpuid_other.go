// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

//go:build !amd64

package boxlite

import (
	"runtime"

	"github.com/klauspost/cpuid/v2"
	gopsutilcpu "github.com/shirou/gopsutil/v4/cpu"
)

func detectHostCPUIdentity() HostCPUIdentity {
	model := cpuid.CPU.BrandName
	if runtime.GOOS == "linux" && normalizeCPUModel(model) == "" {
		model = readLinuxCPUInfoModelName()
	}
	if runtime.GOOS == "linux" && normalizeCPUModel(model) == "" {
		if infos, err := gopsutilcpu.Info(); err == nil {
			for _, info := range infos {
				if normalizeCPUModel(info.ModelName) != "" {
					model = info.ModelName
					break
				}
			}
		}
	}

	vendor := cpuid.CPU.VendorString
	if normalizeCPUModel(vendor) == "" && cpuid.CPU.VendorID != cpuid.VendorUnknown {
		vendor = cpuid.CPU.VendorID.String()
	}

	return buildGenericCPUIdentity(runtime.GOARCH, vendor, model, cpuid.CPU.FeatureSet())
}
