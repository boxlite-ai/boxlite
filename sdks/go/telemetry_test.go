//go:build !boxlite_runner

package boxlite_test

import (
	"os"
	"testing"
)

func TestMain(m *testing.M) {
	if err := os.Setenv("BOXLITE_TELEMETRY", "off"); err != nil {
		panic(err)
	}
	os.Exit(m.Run())
}
