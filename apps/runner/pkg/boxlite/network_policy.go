package boxlite

import (
	"context"

	boxlite "github.com/boxlite-ai/boxlite/sdks/go"
	"github.com/boxlite-ai/runner/pkg/api/dto"
)

// runnerNetworkPolicy translates the trusted task's policy for the native
// Runner entry points. A task without one shapes nothing.
func runnerNetworkPolicy(limit *dto.NetworkRateLimitDTO) boxlite.RunnerNetworkPolicy {
	if limit == nil {
		return boxlite.RunnerNetworkPolicy{}
	}
	return boxlite.RunnerNetworkPolicy{
		TxKbps:               limit.TxKbps,
		RxKbps:               limit.RxKbps,
		TxBurstBytes:         limit.TxBurstBytes,
		RxBurstBytes:         limit.RxBurstBytes,
		TxPps:                limit.TxPps,
		RxPps:                limit.RxPps,
		MaxActiveConnections: limit.MaxActiveConnections,
		MaxNewCps:            limit.MaxNewCps,
		CpsBurst:             limit.CpsBurst,
	}
}

// SetOutboundNetwork replaces policy without starting a stopped box.
func (c *Client) SetOutboundNetwork(ctx context.Context, boxID string, policy boxlite.OutboundNetworkSpec) error {
	p := dto.OutboundNetworkPolicy{Mode: policy.Mode, AllowNet: policy.AllowNet, DenyNet: policy.DenyNet}
	if p.Mode != boxlite.NetworkModeDisabled && p.RequiresNativeIPv6() && !dto.DualStackReady() {
		return &boxlite.Error{Code: boxlite.ErrInvalidState, Message: "Runner lacks native IPv6 connectivity"}
	}
	if err := p.Validate(); err != nil {
		return err
	}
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
	network, err := box.Network()
	if err != nil {
		return err
	}
	defer network.Close()
	return network.UpdateOutbound(ctx, policy)
}
