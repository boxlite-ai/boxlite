//! Network statistics from gvisor-tap-vsock.
//!
//! This module provides safe access to network counters for debugging
//! connection issues and performance analysis.

use serde::{Deserialize, Serialize};

/// Network statistics from a gvproxy instance.
///
/// Design:
/// - Matches Go's NetworkStats struct exactly (DRY)
/// - Serde for JSON deserialization (Boring Code)
/// - All fields public for easy access (No premature encapsulation)
/// - Uses #[serde(rename)] to map Go's PascalCase to Rust's snake_case
///
/// # Example
///
/// ```no_run
/// # use boxlite::net::gvproxy::stats::NetworkStats;
/// let stats_json = r#"{"BytesSent":1024,"BytesReceived":2048,"TCP":{"ForwardMaxInFlightDrop":0,"CurrentEstablished":1,"FailedConnectionAttempts":0,"Retransmits":0,"Timeouts":0}}"#;
/// let stats = NetworkStats::from_json_str(stats_json)?;
/// if stats.tcp.forward_max_inflight_drop > 0 {
///     tracing::warn!(
///         drops = stats.tcp.forward_max_inflight_drop,
///         "Connections dropped due to maxInFlight limit"
///     );
/// }
/// # Ok::<(), serde_json::Error>(())
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NetworkStats {
    /// Total bytes transmitted to the VM
    #[serde(rename = "BytesSent")]
    pub bytes_sent: u64,

    /// Total bytes received from the VM
    #[serde(rename = "BytesReceived")]
    pub bytes_received: u64,

    /// TCP-specific statistics
    #[serde(rename = "TCP")]
    pub tcp: TcpStats,

    /// Optional token-bucket shaper statistics emitted by gvproxy-bridge.
    ///
    /// Absent (`None`) on older `boxlite-shim` binaries that predate shaper
    /// telemetry; always present (zeroed when unlimited) on current bridges.
    #[serde(rename = "Shaper", default)]
    pub shaper: Option<ShaperStats>,
}

/// Token-bucket network shaper statistics from gvproxy-bridge.
///
/// Directions are named from the box's perspective (`Tx*` = guest → host,
/// `Rx*` = host → guest), opposite of gvproxy's host-centric `BytesSent` /
/// `BytesReceived`. `TxThrottledNs` and `RxThrottledNs` accumulate estimated
/// deficit wait time in nanoseconds computed at each throttle event (not actual
/// wall-clock sleep duration).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShaperStats {
    #[serde(rename = "TxThrottledEvents")]
    pub tx_throttled_events: u64,

    #[serde(rename = "TxThrottledNs")]
    pub tx_throttled_ns: u64,

    #[serde(rename = "RxThrottledEvents")]
    pub rx_throttled_events: u64,

    #[serde(rename = "RxThrottledNs")]
    pub rx_throttled_ns: u64,

    #[serde(rename = "RxDroppedFrames")]
    pub rx_dropped_frames: u64,

    #[serde(rename = "RxDroppedBytes")]
    pub rx_dropped_bytes: u64,

    #[serde(rename = "RxDeliveredBytes")]
    pub rx_delivered_bytes: u64,

    /// Phase 2 observability-only active TCP connection count (`None` on Phase 1 shims).
    #[serde(rename = "ActiveTcpConnections", default)]
    pub active_tcp_connections: Option<u64>,

    /// Phase 2 observability-only active UDP flow count (`None` on Phase 1 shims).
    #[serde(rename = "ActiveUdpFlows", default)]
    pub active_udp_flows: Option<u64>,

    /// Phase 2 connections/flows rejected by the active cap (`None` on Phase 1 shims).
    #[serde(rename = "ConnRejectedActive", default)]
    pub conn_rejected_active: Option<u64>,

    /// Phase 2 connections/flows rejected by the CPS bucket (`None` on Phase 1 shims).
    #[serde(rename = "ConnRejectedCps", default)]
    pub conn_rejected_cps: Option<u64>,
}

/// TCP layer statistics.
///
/// Design:
/// - snake_case to follow Rust conventions (Go uses PascalCase)
/// - Explicit doc comments on critical fields
/// - Uses #[serde(rename)] to map Go's PascalCase to Rust's snake_case
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TcpStats {
    /// **Critical for debugging connection slowness.**
    ///
    /// Number of SYN packets dropped because the TCP forwarder
    /// maxInFlight=10 limit was exceeded.
    ///
    /// If this counter is >0, it proves connections are being dropped
    /// due to insufficient concurrent connection slots.
    ///
    /// **Solution:** Increase maxInFlight from 10 to 1000 in tcp.go
    #[serde(rename = "ForwardMaxInFlightDrop")]
    pub forward_max_inflight_drop: u64,

    /// Current connections in ESTABLISHED state
    #[serde(rename = "CurrentEstablished")]
    pub current_established: u64,

    /// Total failed connection attempts
    #[serde(rename = "FailedConnectionAttempts")]
    pub failed_connection_attempts: u64,

    /// Total TCP segments retransmitted (performance indicator)
    #[serde(rename = "Retransmits")]
    pub retransmits: u64,

    /// Number of RTO (retransmission timeout) events
    #[serde(rename = "Timeouts")]
    pub timeouts: u64,
}

impl NetworkStats {
    /// Parses NetworkStats from JSON string.
    ///
    /// Design:
    /// - Single Responsibility: Only parsing, no FFI
    /// - Explicit Errors: Returns specific serde_json::Error
    /// - Boring Code: Direct serde deserialization
    ///
    /// Naming alternatives considered:
    /// - from_json, parse, decode, deserialize, from_json_str ✅
    pub fn from_json_str(json: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(json)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_deserialize_network_stats() {
        let json = r#"{
            "BytesSent": 1024,
            "BytesReceived": 2048,
            "TCP": {
                "ForwardMaxInFlightDrop": 100,
                "CurrentEstablished": 5,
                "FailedConnectionAttempts": 2,
                "Retransmits": 10,
                "Timeouts": 1
            }
        }"#;

        let stats = NetworkStats::from_json_str(json).unwrap();
        assert_eq!(stats.bytes_sent, 1024);
        assert_eq!(stats.tcp.forward_max_inflight_drop, 100);
        assert_eq!(stats.shaper, None);
    }

    #[test]
    fn test_deserialize_network_stats_with_shaper() {
        let json = r#"{
            "BytesSent": 1024,
            "BytesReceived": 2048,
            "TCP": {
                "ForwardMaxInFlightDrop": 0,
                "CurrentEstablished": 1,
                "FailedConnectionAttempts": 0,
                "Retransmits": 0,
                "Timeouts": 0
            },
            "Shaper": {
                "TxThrottledEvents": 4,
                "TxThrottledNs": 25000000,
                "RxThrottledEvents": 7,
                "RxThrottledNs": 12500000,
                "RxDroppedFrames": 2,
                "RxDroppedBytes": 3000,
                "RxDeliveredBytes": 99000,
                "ActiveTcpConnections": 5,
                "ActiveUdpFlows": 3,
                "ConnRejectedActive": 11,
                "ConnRejectedCps": 13
            }
        }"#;

        let stats = NetworkStats::from_json_str(json).unwrap();
        assert_eq!(
            stats.shaper,
            Some(ShaperStats {
                tx_throttled_events: 4,
                tx_throttled_ns: 25_000_000,
                rx_throttled_events: 7,
                rx_throttled_ns: 12_500_000,
                rx_dropped_frames: 2,
                rx_dropped_bytes: 3_000,
                rx_delivered_bytes: 99_000,
                active_tcp_connections: Some(5),
                active_udp_flows: Some(3),
                conn_rejected_active: Some(11),
                conn_rejected_cps: Some(13),
            })
        );
    }

    #[test]
    fn test_deserialize_network_stats_with_phase1_shaper_leaves_phase2_none() {
        let json = r#"{
            "BytesSent": 0,
            "BytesReceived": 0,
            "TCP": {
                "ForwardMaxInFlightDrop": 0,
                "CurrentEstablished": 0,
                "FailedConnectionAttempts": 0,
                "Retransmits": 0,
                "Timeouts": 0
            },
            "Shaper": {
                "TxThrottledEvents": 0,
                "TxThrottledNs": 0,
                "RxThrottledEvents": 0,
                "RxThrottledNs": 0,
                "RxDroppedFrames": 0,
                "RxDroppedBytes": 0,
                "RxDeliveredBytes": 0
            }
        }"#;

        let stats = NetworkStats::from_json_str(json).unwrap();
        assert_eq!(stats.shaper, Some(ShaperStats::default()));
    }

    #[test]
    fn test_deserialize_invalid_json() {
        let result = NetworkStats::from_json_str("invalid");
        assert!(result.is_err());
    }

    #[test]
    fn test_stats_equality() {
        // Test uses snake_case field names (Rust side)
        // but deserialization handles PascalCase (Go/JSON side)
        let stats1 = NetworkStats {
            bytes_sent: 1024,
            bytes_received: 2048,
            tcp: TcpStats {
                forward_max_inflight_drop: 0,
                current_established: 1,
                failed_connection_attempts: 0,
                retransmits: 0,
                timeouts: 0,
            },
            shaper: None,
        };

        let stats2 = stats1.clone();
        assert_eq!(stats1, stats2);
    }
}
