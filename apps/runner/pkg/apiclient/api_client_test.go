// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package apiclient

import (
	"sync"
	"testing"

	"github.com/boxlite-ai/runner/cmd/runner/config"
)

func TestConcurrentRunnerAPIClients(t *testing.T) {
	t.Setenv("BOXLITE_API_URL", "http://127.0.0.1")
	t.Setenv("BOXLITE_RUNNER_TOKEN", "test-token")
	t.Setenv("RUNNER_DOMAIN", "runner.test")
	if _, err := config.GetConfig(); err != nil {
		t.Fatal(err)
	}
	var workers sync.WaitGroup
	start := make(chan struct{})
	for range 2 {
		workers.Go(func() {
			<-start
			client, err := GetApiClient()
			if err != nil || client.GetConfig().DefaultHeader[BoxliteSourceHeader] != "runner" {
				t.Errorf("construct Runner API client: %v", err)
			}
		})
	}
	close(start)
	workers.Wait()
}
