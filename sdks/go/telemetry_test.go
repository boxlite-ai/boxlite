//go:build !boxlite_runner

package boxlite_test

import (
	"errors"
	"os"
	"path/filepath"
	"testing"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
)

func TestMain(m *testing.M) {
	boxlite.SetTelemetryEnabled(false)
	os.Exit(m.Run())
}

func TestTelemetryDoesNotInitializeRuntimeOrWritePreferences(t *testing.T) {
	home := filepath.Join(t.TempDir(), "unused")
	t.Setenv("BOXLITE_HOME", home)
	t.Cleanup(func() { boxlite.SetTelemetryEnabled(false) })
	for _, enabled := range []bool{false, true} {
		boxlite.SetTelemetryEnabled(enabled)
		if _, err := os.Stat(home); !errors.Is(err, os.ErrNotExist) {
			t.Fatalf("SetTelemetryEnabled(%t) touched home: %v", enabled, err)
		}
	}
}
