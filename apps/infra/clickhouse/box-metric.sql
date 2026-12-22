-- SPDX-License-Identifier: AGPL-3.0-only
-- Copyright (c) 2026 BoxLite AI
CREATE DATABASE IF NOT EXISTS otel;

CREATE TABLE IF NOT EXISTS otel.box_metric
(
    organization_id String,
    box_id String,
    timestamp DateTime64(3, 'UTC'),
    cpu_percent Nullable(Float32),
    memory_bytes Nullable(UInt64),
    memory_total_bytes Nullable(UInt64),
    disk_used_bytes Nullable(UInt64),
    disk_total_bytes Nullable(UInt64),
    -- Host perspective: bytes sent to the Box (RX), received from it (TX).
    network_bytes_sent Nullable(UInt64),
    network_bytes_received Nullable(UInt64)
)
ENGINE = MergeTree
PARTITION BY toDate(timestamp)
ORDER BY (organization_id, box_id, timestamp)
TTL toDateTime(timestamp) + INTERVAL 7 DAY DELETE;
