package controllers

import (
	"encoding/json"
	"errors"
	"io"
	"net/http"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
	"github.com/boxlite-ai/runner/pkg/runner"
	"github.com/gin-gonic/gin"
)

// An extended update has exactly one top-level field. Check presence before
// decoding so nulls and empty strings cannot disguise mixed wire formats.
func decodeOutboundReplacement(body io.Reader) (dto.OutboundNetworkPolicy, error) {
	var policy dto.OutboundNetworkPolicy
	data, err := io.ReadAll(body)
	if err != nil {
		return policy, err
	}
	var fields map[string]json.RawMessage
	if err := json.Unmarshal(data, &fields); err != nil {
		return policy, err
	}
	if nested, ok := fields["outbound"]; ok {
		if len(fields) != 1 {
			return policy, errors.New("mixed outbound policy")
		}
		data = nested
	} else {
		for key := range fields {
			if key != "mode" && key != "allow_net" {
				return policy, errors.New("invalid flat outbound policy")
			}
		}
	}
	if err := json.Unmarshal(data, &policy); err != nil {
		return policy, err
	}
	if policy.Unmarked {
		return policy, errors.New("historical encoding is reserved for jobs")
	}
	return policy, policy.Validate()
}

// BoxliteSetOutboundNetwork handles a complete replacement, never a patch.
func BoxliteSetOutboundNetwork(ctx *gin.Context) {
	if len(ctx.Request.Header.Values("If-Match")) != 0 || len(ctx.Request.Header.Values("X-Boxlite-Outbound-Revision")) != 0 {
		respondError(ctx, http.StatusBadRequest, "conditional outbound updates are unsupported", "InvalidArgumentError", "invalid_argument")
		return
	}
	policy, err := decodeOutboundReplacement(http.MaxBytesReader(ctx.Writer, ctx.Request.Body, 64<<10))
	if err != nil {
		respondError(ctx, http.StatusBadRequest, "invalid outbound policy", "InvalidArgumentError", "invalid_argument")
		return
	}
	r, err := runner.GetInstance(nil)
	if err != nil {
		respondError(ctx, 500, "runner unavailable", "InternalError", "internal_error")
		return
	}
	if err := r.Boxlite.SetOutboundNetwork(ctx.Request.Context(), ctx.Param("boxId"), boxlite.OutboundNetworkSpec{
		Mode: policy.Mode, AllowNet: policy.AllowNet, DenyNet: policy.DenyNet,
	}); err != nil {
		respondCopyError(ctx, err)
		return
	}
	if policy.AllowNet == nil {
		policy.AllowNet = []string{}
	}
	body := gin.H{"mode": policy.Mode, "allow_net": policy.AllowNet}
	if policy.DenyNet != nil {
		body["deny_net"] = policy.DenyNet
	}
	ctx.JSON(http.StatusOK, body)
}

// BoxliteProxyProof is read-only and takes no route or credential from HTTP.
func BoxliteProxyProof(ctx *gin.Context) {
	r, err := runner.GetInstance(nil)
	if err == nil && r.Boxlite != nil {
		proof, err := r.Boxlite.ProxyProof(ctx.Request.Context(), ctx.Param("boxId"))
		if err == nil {
			ctx.Header("Cache-Control", "no-store")
			ctx.Data(http.StatusOK, "application/json", proof)
			return
		}
	}
	respondError(ctx, 409, "proxy proof unavailable", "Conflict", "proxy_unavailable")
}
