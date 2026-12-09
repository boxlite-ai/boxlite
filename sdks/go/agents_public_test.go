//go:build !boxlite_runner

package boxlite_test

import (
	"reflect"
	"strings"
	"testing"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
)

func TestAgentSDKMethodSet(t *testing.T) {
	var agent *boxlite.Agent
	if agent.ID() != "" {
		t.Fatal("nil agent returned an ID")
	}
	for _, handle := range []any{(*boxlite.Agents)(nil), agent, (*boxlite.AgentTurn)(nil)} {
		typ := reflect.TypeOf(handle)
		for i := 0; i < typ.NumMethod(); i++ {
			method := typ.Method(i)
			if method.Name == "Implementation" || strings.HasSuffix(method.Name, "WithPresence") {
				t.Errorf("ordinary SDK exposes Runner method %v.%s", typ, method.Name)
			}
		}
	}
}
