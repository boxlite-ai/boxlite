//go:build boxlite_runner

package boxlite

import "testing"

func TestRunnerUninitializedAgentIdentityIsEmpty(t *testing.T) {
	for _, agent := range []*Agent{nil, {}} {
		if agent.ID() != "" || agent.Implementation() != "" {
			t.Fatal("uninitialized identity must be empty")
		}
	}
}
