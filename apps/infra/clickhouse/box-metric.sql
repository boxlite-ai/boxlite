-- SPDX-License-Identifier: AGPL-3.0-only
-- Copyright (c) 2026 BoxLite AI
CREATE DATABASE IF NOT EXISTS otel;

CREATE TABLE IF NOT EXISTS otel.box_metric
(
    organization_id String CODEC(ZSTD(1)),
    box_id String CODEC(ZSTD(1)),
    timestamp DateTime64(3, 'UTC') CODEC(Delta(8), ZSTD(1)),
    cpu_percent Nullable(Float32) CODEC(ZSTD(1)),
    memory_bytes Nullable(UInt64) CODEC(ZSTD(1)),
    memory_total_bytes Nullable(UInt64) CODEC(ZSTD(1)),
    disk_used_bytes Nullable(UInt64) CODEC(ZSTD(1)),
    disk_total_bytes Nullable(UInt64) CODEC(ZSTD(1)),
    -- Host perspective: bytes sent to the Box (RX), received from it (TX).
    network_bytes_sent Nullable(UInt64) CODEC(ZSTD(1)),
    network_bytes_received Nullable(UInt64) CODEC(ZSTD(1))
)
ENGINE = MergeTree
PARTITION BY toDate(timestamp)
ORDER BY (organization_id, box_id, timestamp)
TTL toDateTime(timestamp) + INTERVAL 7 DAY DELETE
SETTINGS index_granularity = 8192, ttl_only_drop_parts = 1;
