//go:build unix && boxlite_runner

package boxlite

import "context"

// RunnerOutboundStatus binds an outbound observation to the current Box boot.
type RunnerOutboundStatus struct {
	OutboundStatus
	BootID string `json:"boot_id,omitempty"`
}

// OutboundStatus optionally returns the boot observed with the policy.
// A returned error clears the supplied boot identifier. An uncertain status
// can retain the original boot even when live observation failed.
func (n *Network) OutboundStatus(ctx context.Context, bootID ...*string) (OutboundStatus, error) {
	if len(bootID) == 0 {
		var result OutboundStatus
		err := n.readOutbound(ctx, readStatus, &result)
		return result, err
	}
	if len(bootID) != 1 || bootID[0] == nil {
		return OutboundStatus{}, &Error{Code: ErrInvalidArgument, Message: "expected one outbound boot output"}
	}
	*bootID[0] = ""
	var result RunnerOutboundStatus
	if err := n.readOutbound(ctx, readRecoveryStatus, &result); err != nil {
		return OutboundStatus{}, err
	}
	*bootID[0] = result.BootID
	return result.OutboundStatus, nil
}

// ReplaceOutboundSnapshot resumes a reservation when the caller supplies its observed boot.
// Only omission selects an ordinary conditional replacement.
func (n *Network) ReplaceOutboundSnapshot(ctx context.Context, expected string, candidate OutboundSnapshot, bootID ...string) (OutboundReplaceOutcome, error) {
	if len(bootID) == 0 {
		return n.writeOutboundSnapshot(ctx, "", expected, candidate)
	}
	if len(bootID) != 1 || !ValidOutboundRevision(bootID[0]) {
		return "", &Error{Code: ErrInvalidArgument, Message: "invalid outbound boot identity"}
	}
	return n.writeOutboundSnapshot(ctx, bootID[0], expected, candidate)
}
