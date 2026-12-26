//go:build !boxlite_runner

package boxlite_test

import (
	"reflect"
	"strings"
	"testing"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
)

func TestPublicSDKOmitsRunnerMethods(t *testing.T) {
	for _, handle := range []any{(*boxlite.Runtime)(nil), (*boxlite.Box)(nil), (*boxlite.Mount)(nil)} {
		typ := reflect.TypeOf(handle)
		for i := 0; i < typ.NumMethod(); i++ {
			if name := typ.Method(i).Name; strings.HasPrefix(name, "Runner") {
				t.Errorf("ordinary SDK exposes %v.%s", typ, name)
			}
		}
	}
}
