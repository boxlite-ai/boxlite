//go:build boxlite_runner

package boxlite

import (
	"context"
	"encoding/json"
	"errors"
	"testing"
)

func TestNetworkThrottleMetricsDistinguishesZeroAndNull(t *testing.T) {
	var zero NetworkThrottleMetrics
	zeroPayload := `{
		"network_tx_throttled_events": 0,
		"network_tx_throttled_ms": 0,
		"network_rx_throttled_events": 0,
		"network_rx_throttled_ms": 0,
		"network_rx_dropped_frames": 0,
		"network_rx_dropped_bytes": 0,
		"network_rx_delivered_bytes": 0,
		"network_active_tcp_connections": 0,
		"network_active_udp_flows": 0,
		"network_conn_rejected_active": 0,
		"network_conn_rejected_cps": 0
	}`
	if err := json.Unmarshal([]byte(zeroPayload), &zero); err != nil {
		t.Fatalf("unmarshal zero payload: %v", err)
	}
	for name, ptr := range map[string]*uint64{
		"network_tx_throttled_events":    zero.NetworkTxThrottledEvents,
		"network_tx_throttled_ms":        zero.NetworkTxThrottledMs,
		"network_rx_throttled_events":    zero.NetworkRxThrottledEvents,
		"network_rx_throttled_ms":        zero.NetworkRxThrottledMs,
		"network_rx_dropped_frames":      zero.NetworkRxDroppedFrames,
		"network_rx_dropped_bytes":       zero.NetworkRxDroppedBytes,
		"network_rx_delivered_bytes":     zero.NetworkRxDeliveredBytes,
		"network_active_tcp_connections": zero.NetworkActiveTcpConnections,
		"network_active_udp_flows":       zero.NetworkActiveUdpFlows,
		"network_conn_rejected_active":   zero.NetworkConnRejectedActive,
		"network_conn_rejected_cps":      zero.NetworkConnRejectedCps,
	} {
		if ptr == nil || *ptr != 0 {
			t.Fatalf("%s = %v, want non-nil 0", name, ptr)
		}
	}

	var absent NetworkThrottleMetrics
	nullPayload := `{
		"network_tx_throttled_events": null,
		"network_tx_throttled_ms": null,
		"network_rx_throttled_events": null,
		"network_rx_throttled_ms": null,
		"network_rx_dropped_frames": null,
		"network_rx_dropped_bytes": null,
		"network_rx_delivered_bytes": null,
		"network_active_tcp_connections": null,
		"network_active_udp_flows": null,
		"network_conn_rejected_active": null,
		"network_conn_rejected_cps": null
	}`
	if err := json.Unmarshal([]byte(nullPayload), &absent); err != nil {
		t.Fatalf("unmarshal null payload: %v", err)
	}
	for name, ptr := range map[string]*uint64{
		"network_tx_throttled_events":    absent.NetworkTxThrottledEvents,
		"network_tx_throttled_ms":        absent.NetworkTxThrottledMs,
		"network_rx_throttled_events":    absent.NetworkRxThrottledEvents,
		"network_rx_throttled_ms":        absent.NetworkRxThrottledMs,
		"network_rx_dropped_frames":      absent.NetworkRxDroppedFrames,
		"network_rx_dropped_bytes":       absent.NetworkRxDroppedBytes,
		"network_rx_delivered_bytes":     absent.NetworkRxDeliveredBytes,
		"network_active_tcp_connections": absent.NetworkActiveTcpConnections,
		"network_active_udp_flows":       absent.NetworkActiveUdpFlows,
		"network_conn_rejected_active":   absent.NetworkConnRejectedActive,
		"network_conn_rejected_cps":      absent.NetworkConnRejectedCps,
	} {
		if ptr != nil {
			t.Fatalf("%s = %v, want nil", name, *ptr)
		}
	}
}

func TestRunnerNetworkThrottleMetricsRejectsClosedBox(t *testing.T) {
	var b *Box
	_, err := b.RunnerNetworkThrottleMetrics(context.Background())
	if !errors.Is(err, errBoxClosed) {
		t.Fatalf("err = %v, want errBoxClosed", err)
	}
}
