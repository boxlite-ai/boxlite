// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package executor

import (
	"context"
	"encoding/json"

	sdk "github.com/boxlite-ai/boxlite/sdks/go"
	bl "github.com/boxlite-ai/runner/pkg/boxlite"
)

type gateRelease struct {
	Key        bootIdentity    `json:"key"`
	Epoch      string          `json:"epoch"`
	Generation string          `json:"generation"`
	Outbound   json.RawMessage `json:"outbound,omitempty"`
}

type routeControl struct {
	RunnerID string          `json:"runner_id"`
	Epoch    string          `json:"epoch,omitempty"`
	Command  json.RawMessage `json:"command"`
}

func (w ProxyWork) control(ctx context.Context, runtime *bl.Client, grant func(context.Context, string) (bl.ProtectedBootAdmission, error)) (ProxyBootResult, error) {
	operation := sdk.ProtectedOutboundControl
	if w.Operation == "release-gate" {
		operation = sdk.ProtectedBootReleaseGate
	}
	receipt, id, err := runtime.AuthorizeEpochControl(ctx, w.BoxID, operation, func(native string) (any, error) {
		admission, err := grant(ctx, native)
		if err != nil || admission.NativeID != native {
			return nil, errProxyWork
		}
		return w.controlPayload(admission)
	})
	if err != nil {
		return ProxyBootResult{}, err
	}
	return ProxyBootResult{BoxID: w.BoxID, NativeID: id, Receipt: receipt}, nil
}

func (w ProxyWork) controlPayload(admission bl.ProtectedBootAdmission) (any, error) {
	if w.Operation == "release-gate" {
		var gate gateRelease
		if w.decode(&gate) != nil || !gate.Key.matches(w.RunnerID) || gate.Generation == "" ||
			gate.Epoch == "" || gate.Epoch != admission.Epoch || len(admission.AppliedCommand) != 0 {
			return nil, errProxyWork
		}
		return gate, nil
	}
	var route routeControl
	var command map[string]json.RawMessage
	if w.Operation != "managed-route" || w.decode(&route) != nil || route.RunnerID != w.RunnerID ||
		route.Epoch != admission.Epoch || json.Unmarshal(route.Command, &command) != nil {
		return nil, errProxyWork
	}
	var op string
	if json.Unmarshal(command["operation"], &op) != nil || (op != "inspect" && route.Epoch == "") {
		return nil, errProxyWork
	}
	switch op {
	case "inspect":
		if len(command) != 1 {
			return nil, errProxyWork
		}
	case "prepare", "retire_prepared", "settle_unbind", "release_udp":
	case "apply":
		// Only the authorization response inside the lease may carry credentials.
		var applied struct {
			Operation string `json:"operation"`
			AttemptID string `json:"attempt_id"`
		}
		var attempt string
		if len(command) != 2 || json.Unmarshal(command["attempt_id"], &attempt) != nil || attempt == "" ||
			json.Unmarshal(admission.AppliedCommand, &applied) != nil || applied.Operation != op || applied.AttemptID != attempt {
			return nil, errProxyWork
		}
		route.Command = admission.AppliedCommand
	default:
		return nil, errProxyWork
	}
	if op != "apply" && len(admission.AppliedCommand) > 0 {
		return nil, errProxyWork
	}
	return struct {
		routeControl
		DoHURL     string `json:"doh_url"`
		DoHAddress string `json:"doh_address"`
	}{route, "https://cloudflare-dns.com/dns-query", "1.1.1.1:443"}, nil
}
