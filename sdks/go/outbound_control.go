//go:build unix && !boxlite_runner

package boxlite

import "context"

// OutboundStatus reads comparison status without waiting for a pending policy writer.
// Cancellation is checked before the blocking native call, as with UpdateOutbound.
func (n *Network) OutboundStatus(ctx context.Context) (OutboundStatus, error) {
	var result OutboundStatus
	err := n.readOutboundStatus(ctx, 0, &result)
	return result, err
}

// ReplaceOutboundSnapshot applies a trusted coordinator's complete candidate.
// The coordinator allocates a fresh Box-scoped revision once and preserves it end to end.
// A rejected precondition is a distinct outcome; errors can leave application uncertain.
func (n *Network) ReplaceOutboundSnapshot(ctx context.Context, expected string, candidate OutboundSnapshot) (OutboundReplaceOutcome, error) {
	return n.writeOutboundSnapshot(ctx, "", expected, candidate)
}
