package boxlite

import (
	"context"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
)

// SetOutboundNetwork replaces policy without starting a stopped box.
func (c *Client) SetOutboundNetwork(ctx context.Context, boxID string, policy boxlite.OutboundNetworkSpec, updatedAtMs uint64) error {
	if err := (dto.OutboundNetworkPolicy{Mode: policy.Mode, AllowNet: policy.AllowNet}).Validate(); err != nil {
		return err
	}
	lease, err := c.lockCheckpointTarget(ctx, boxID)
	if err != nil {
		return err
	}
	defer lease.Close()
	info, err := c.nativeBoxInfo(ctx, boxID)
	if err != nil {
		return err
	}
	if !guestDialable(info.State) {
		return &boxlite.Error{Code: boxlite.ErrInvalidState, Message: "outbound policy updates require a running box"}
	}
	box, err := c.getOrFetchBox(ctx, boxID)
	if err != nil {
		return err
	}
	if updatedAtMs != 0 {
		if policy.AllowNet == nil {
			policy.AllowNet = []string{}
		}
		_, err := box.RunnerProtectedBoot(ctx, boxlite.RunnerStampedOutbound, struct {
			UpdatedAtMs uint64                    `json:"updated_at_ms"`
			Policy      dto.OutboundNetworkPolicy `json:"policy"`
		}{updatedAtMs, dto.OutboundNetworkPolicy{Mode: policy.Mode, AllowNet: policy.AllowNet}})
		return err
	}
	network, err := box.Network()
	if err != nil {
		return err
	}
	defer network.Close()
	return network.UpdateOutbound(ctx, policy)
}
