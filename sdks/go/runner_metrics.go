//go:build boxlite_runner

package boxlite

/*
#include "bridge.h"

typedef void (*RunnerNetworkThrottleMetricsCallback)(char*, CBoxliteError*, void*);
extern enum BoxliteErrorCode boxlite_internal_runner_box_network_throttle_metrics(
    CBoxHandle*, RunnerNetworkThrottleMetricsCallback, void*, CBoxliteError*);
extern void goBoxliteOnNetworkThrottleMetrics(char*, CBoxliteError*, void*);
static inline RunnerNetworkThrottleMetricsCallback cbNetworkThrottleMetrics(void) {
    return goBoxliteOnNetworkThrottleMetrics;
}
*/
import "C"
import (
	"context"
	"encoding/json"
	"runtime/cgo"
	"unsafe"
)

// NetworkThrottleMetrics holds internal per-box shaper throttle counters for Runner.
//
// Pointer fields strictly distinguish 0 (shaper telemetry supported, unthrottled)
// from nil (unavailable: older boxlite-shim, disabled networking, or /stats failure).
// Directions follow the box's perspective (Tx = guest -> host, Rx = host -> guest).
type NetworkThrottleMetrics struct {
	NetworkTxThrottledEvents    *uint64 `json:"network_tx_throttled_events"`
	NetworkTxThrottledMs        *uint64 `json:"network_tx_throttled_ms"`
	NetworkRxThrottledEvents    *uint64 `json:"network_rx_throttled_events"`
	NetworkRxThrottledMs        *uint64 `json:"network_rx_throttled_ms"`
	NetworkRxDroppedFrames      *uint64 `json:"network_rx_dropped_frames"`
	NetworkRxDroppedBytes       *uint64 `json:"network_rx_dropped_bytes"`
	NetworkRxDeliveredBytes     *uint64 `json:"network_rx_delivered_bytes"`
	NetworkActiveTcpConnections *uint64 `json:"network_active_tcp_connections"`
	NetworkActiveUdpFlows       *uint64 `json:"network_active_udp_flows"`
	NetworkConnRejectedActive   *uint64 `json:"network_conn_rejected_active"`
	NetworkConnRejectedCps      *uint64 `json:"network_conn_rejected_cps"`
}

// RunnerNetworkThrottleMetrics reads internal per-box network shaper throttle
// metrics without advancing the CPU sampling window or invoking guest RPCs.
func (b *Box) RunnerNetworkThrottleMetrics(ctx context.Context) (*NetworkThrottleMetrics, error) {
	if b == nil || b.runtime == nil {
		return nil, errBoxClosed
	}
	rt := b.runtime
	select {
	case <-rt.closing:
		return nil, ErrRuntimeClosed
	default:
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	rt.ensureDrainRunning()
	boxHandle, unlock, err := b.acquire()
	if err != nil {
		return nil, err
	}

	result := make(chan handleResult[*C.char], 1)
	handle := registerHandleForDispatch(cgo.NewHandle(result))
	var cerr C.CBoxliteError
	code := C.boxlite_internal_runner_box_network_throttle_metrics(
		boxHandle,
		C.cbNetworkThrottleMetrics(),
		handleToPtr(handle),
		&cerr,
	)
	unlock()
	if code != C.Ok {
		deleteHandleForDispatch(handle)
		return nil, freeError(&cerr)
	}

	dispose := func(value *C.char) {
		if value != nil {
			freeBoxliteString(value)
		}
	}

	select {
	case completed := <-result:
		defer dispose(completed.value)
		if completed.err != nil {
			return nil, completed.err
		}
		var metrics NetworkThrottleMetrics
		if err := json.Unmarshal([]byte(cString(completed.value)), &metrics); err != nil {
			return nil, &Error{Code: ErrInternal, Message: "invalid network throttle metrics response"}
		}
		return &metrics, nil
	case <-ctx.Done():
		abandonOwnedResult(result, handle, dispose)
		return nil, ctx.Err()
	case <-rt.closing:
		abandonOwnedResult(result, handle, dispose)
		return nil, ErrRuntimeClosed
	}
}

//export goBoxliteOnNetworkThrottleMetrics
func goBoxliteOnNetworkThrottleMetrics(json *C.char, errPtr *C.CBoxliteError, userData unsafe.Pointer) {
	deliverOwnedString(json, errPtr, userData)
}
