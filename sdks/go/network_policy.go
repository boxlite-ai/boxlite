//go:build unix

package boxlite

/*
#include "bridge.h"
#include <stdlib.h>
*/
import "C"
import (
	"context"
	"encoding/json"
	"runtime"
	"unsafe"
)

// UpdateInbound replaces inbound policy. A non-empty AllowNet is unsupported.
func (n *Network) UpdateInbound(ctx context.Context, spec InboundNetworkSpec) error {
	if spec.Mode == "" {
		spec.Mode = NetworkModeDisabled
	}
	return n.setPolicy(ctx, spec.Mode, spec.AllowNet, nil, true, nil)
}

// UpdateOutbound replaces outbound policy and its entire allowlist.
// Omit DenyNet only when there are no denies. Like Tunnel, cancellation is
// checked before the blocking native call; a timeout can leave an applied policy.
func (n *Network) UpdateOutbound(ctx context.Context, spec OutboundNetworkSpec) error {
	if spec.Mode == "" {
		spec.Mode = NetworkModeEnabled
	}
	return n.setPolicy(ctx, spec.Mode, spec.AllowNet, spec.DenyNet, false, nil)
}

// OutboundUDPMode controls datagram routing on a proxy-bound Cloud Box.
type OutboundUDPMode string

const (
	UDPBlocked OutboundUDPMode = "blocked"
	UDPProxy   OutboundUDPMode = "proxy"
)

// UpdateOutboundWithUDP replaces the entire ruleset and sets UDP routing.
func (n *Network) UpdateOutboundWithUDP(ctx context.Context, spec OutboundNetworkSpec, udp OutboundUDPMode) error {
	if spec.Mode == "" {
		spec.Mode = NetworkModeEnabled
	}
	return n.setPolicy(ctx, spec.Mode, spec.AllowNet, spec.DenyNet, false, &udp)
}

func (n *Network) setPolicy(ctx context.Context, mode NetworkMode, rules, denies []string, inbound bool, udp *OutboundUDPMode) error {
	if rules == nil {
		rules = []string{}
	}
	var denyNet *[]string
	if denies != nil {
		denyNet = &denies
	}
	body, err := json.Marshal(struct {
		Mode     NetworkMode      `json:"mode"`
		AllowNet []string         `json:"allow_net"`
		DenyNet  *[]string        `json:"deny_net,omitempty"`
		UDP      *OutboundUDPMode `json:"udp,omitempty"`
	}{mode, rules, denyNet, udp})
	if err != nil {
		return err
	}
	return n.sendPolicy(ctx, body, inbound)
}
func (n *Network) sendPolicy(ctx context.Context, body []byte, inbound bool) error {
	if n == nil {
		return ErrRuntimeClosed
	}
	n.mu.Lock()
	defer n.mu.Unlock()
	if n.handle == nil {
		return ErrRuntimeClosed
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	encoded := C.CString(string(body))
	defer C.free(unsafe.Pointer(encoded))
	defer runtime.KeepAlive(n)
	var cerr C.CBoxliteError
	var code C.enum_BoxliteErrorCode
	if inbound {
		code = C.boxlite_network_update_inbound(n.handle, encoded, &cerr)
	} else {
		code = C.boxlite_network_update_outbound(n.handle, encoded, &cerr)
	}
	if code != C.Ok {
		return freeError(&cerr)
	}
	return nil
}
