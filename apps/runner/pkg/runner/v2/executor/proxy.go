// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0
package executor

import (
	"context"
	"encoding/json"
	"errors"

	api "github.com/boxlite-ai/boxlite/libs/api-client-go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	bl "github.com/boxlite-ai/runner/pkg/boxlite"
)

var errGrant = errors.New("proxy grant unavailable")

type proxyRequest struct {
	Action     string          `json:"action"`
	Capability string          `json:"capability"`
	Ticket     bl.ProxyTicket  `json:"ticket"`
	Proof      json.RawMessage `json:"proof,omitempty"`
}

// Keep the native operation and the primary confirmation serialized with
// ordinary work. A second poll must obtain a fresh grant after taking the lock.
func (e *Executor) ProxyWork(ctx context.Context, t bl.ProxyTicket, post func(any, any) error) error {
	native, ok := e.backend.(interface{ BoxliteClient() *bl.Client })
	if !ok || native.BoxliteClient() == nil {
		return errGrant
	}
	client := native.BoxliteClient()
	unlock := e.lockBox(ctx, t.Box)
	defer unlock()
	for range 4 {
		var grant struct {
			Command json.RawMessage
			Payload struct {
				BootLimits dto.BootLimits
				Create     json.RawMessage
				Metadata   map[string]string
			}
		}
		request := proxyRequest{Action: "authorize", Ticket: t, Capability: dto.OutboundProxyCapability}
		if post(request, &grant) != nil {
			return errGrant
		}
		var cmd bl.ProxyCommand
		if json.Unmarshal(grant.Command, &cmd) != nil {
			return errGrant
		}
		var create *dto.CreateBoxDTO
		if data := grant.Payload.Create; len(data) > 0 {
			var payload createBoxJobPayload
			encoded := string(data)
			job := api.Job{ResourceType: "BOX", ResourceId: t.Box, Payload: &encoded}
			if cmd.Operation != "boot" || json.Unmarshal(data, &payload) != nil || payload.Id != t.Box || validateCreateSecrets(&job, payload) != nil {
				return errGrant
			}
			decoded, err := createWithOutbound(payload, t.Box)
			if err != nil {
				return errGrant
			}
			create = &decoded
			grant.Payload.BootLimits = payload.BootLimits
			if payload.SecretCredential != nil {
				if err := e.resolveCreateSecrets(ctx, create, payload.SecretCredential.Token); err != nil {
					return errGrant
				}
			}
		}
		if cmd.Operation == "boot" {
			command, err := bl.WithBootLimits(grant.Command, grant.Payload.BootLimits)
			if err != nil {
				return errGrant
			}
			grant.Command = command
		}
		proof, err := client.RunProxy(ctx, t, grant.Command, create, grant.Payload.Metadata)
		if err != nil {
			return errGrant
		}
		request.Proof = proof
		request.Action = "confirm"
		switch cmd.Operation {
		case "retire":
			request.Action = "retired"
		case "stop", "verify_exit":
			request.Action = "stopped"
		}
		var ack struct{ Status string }
		if post(request, &ack) != nil && post(request, &ack) != nil {
			return errGrant
		}
		switch ack.Status {
		case "confirmed":
			if cmd.Operation == "gate" {
				var owner struct {
					Gate struct{ Epoch, Generation string }
				}
				if json.Unmarshal(cmd.Owner, &owner) != nil {
					return errGrant
				}
				if owner.Gate.Generation == t.Attempt {
					return client.CommitProxy(ctx, t, owner.Gate.Epoch)
				}
			}
			return nil
		case "release", "release_udp", "settle_unbind", "retire":
		default:
			return errGrant
		}
	}
	return errGrant
}
