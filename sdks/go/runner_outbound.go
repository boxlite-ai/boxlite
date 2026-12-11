//go:build unix && boxlite_runner

package boxlite

import "context"

// RunnerOutboundStatus binds an outbound observation to the current Box boot.
type RunnerOutboundStatus struct {
	OutboundStatus
	BootID string `json:"boot_id,omitempty"`
}

// RunnerOutboundStatus reads boot-bound status for the private Runner control API.
func (n *Network) RunnerOutboundStatus(ctx context.Context) (RunnerOutboundStatus, error) {
	var result RunnerOutboundStatus
	err := n.readOutboundStatus(ctx, 1, &result)
	return result, err
}

// RunnerReplaceOutboundSnapshot resumes a reservation using its observed boot.
func (n *Network) RunnerReplaceOutboundSnapshot(ctx context.Context, bootID, expected string, candidate OutboundSnapshot) (OutboundReplaceOutcome, error) {
	if !ValidOutboundRevision(bootID) {
		return "", &Error{Code: ErrInvalidArgument, Message: "invalid outbound boot identity"}
	}
	return n.writeOutboundSnapshot(ctx, bootID, expected, candidate)
}
