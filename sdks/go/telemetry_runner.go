//go:build boxlite_runner

package boxlite

import "os"

// Hosted workloads must never enter local installation statistics. The
// client reads this variable when it creates its first runtime.
func init() {
	if err := os.Setenv("BOXLITE_TELEMETRY", "off"); err != nil {
		panic(err)
	}
}
