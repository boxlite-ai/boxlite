// Copyright 2025 BoxLite AI (originally Daytona Platforms Inc.
// Modified by BoxLite AI, 2025-2026
// SPDX-License-Identifier: AGPL-3.0

package apiclient

import (
	"net/http"
	"net/url"
	"strings"

	apiclient "github.com/boxlite-ai/boxlite/libs/api-client-go"
	"github.com/boxlite-ai/runner/cmd/runner/config"
	"go.opentelemetry.io/contrib/instrumentation/net/http/otelhttp"
)

const BoxliteSourceHeader = "X-BoxLite-Source"

func GetApiClient() (*apiclient.APIClient, error) {
	c, err := config.GetConfig()
	if err != nil {
		return nil, err
	}

	serverUrl := c.BoxliteApiUrl

	clientConfig := apiclient.NewConfiguration()
	clientConfig.Servers = apiclient.ServerConfigurations{
		{
			URL: serverUrl,
		},
	}

	clientConfig.AddDefaultHeader("Authorization", "Bearer "+c.ApiToken)

	clientConfig.AddDefaultHeader(BoxliteSourceHeader, "runner")

	newApiClient := apiclient.NewAPIClient(clientConfig)

	newApiClient.GetConfig().HTTPClient = &http.Client{
		Transport: otelhttp.NewTransport(http.DefaultTransport),
	}

	return newApiClient, nil
}

// ProxyChannel is shared by the V2 heartbeat and job intake. An ordinary
// HTTP control plane can still run jobs but cannot exchange proxy credentials.
func ProxyChannel(client *apiclient.APIClient) (*url.URL, string) {
	if client == nil {
		return nil, ""
	}
	config := client.GetConfig()
	if len(config.Servers) != 1 {
		return nil, ""
	}
	base, err := url.Parse(config.Servers[0].URL)
	token, ok := strings.CutPrefix(config.DefaultHeader["Authorization"], "Bearer ")
	if err != nil || base.Scheme != "https" || base.Hostname() == "" || base.User != nil ||
		base.RawQuery != "" || base.Fragment != "" || !ok || token == "" {
		return nil, ""
	}
	return base.JoinPath("runners", "proxy-work"), token
}
