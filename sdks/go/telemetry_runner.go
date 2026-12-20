//go:build boxlite_runner

package boxlite

// Hosted workloads must never enter local installation statistics.
func init() {
	SetTelemetryEnabled(false)
}
