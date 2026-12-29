package dto

import (
	"errors"
	"math"
)

// CPUAllocation preserves omission's historical default while rejecting an
// explicitly invalid value. Both HTTP requests and job payloads use this rule.
// It sets no ceiling: the organization quota bounds what Cloud requests and the
// runtime enforces its technical ceiling.
func CPUAllocation(quota *float64) (float64, error) {
	if quota == nil {
		return 1, nil
	}
	cores := *quota
	if math.IsNaN(cores) || math.IsInf(cores, 0) || cores < 0.125 || math.Round(cores*1000)/1000 != cores {
		return 0, errors.New("cpuQuota must be at least 0.125, in increments of 0.001 cores")
	}
	return cores, nil
}
