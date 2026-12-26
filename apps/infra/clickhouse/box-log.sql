-- SPDX-License-Identifier: AGPL-3.0-only
-- Copyright (c) 2026 BoxLite AI
CREATE DATABASE IF NOT EXISTS otel;

CREATE TABLE IF NOT EXISTS otel.box_log
(
    organization_id String CODEC(ZSTD(1)),
    box_id String CODEC(ZSTD(1)),
    timestamp DateTime64(3, 'UTC') CODEC(Delta(8), ZSTD(1)),
    source LowCardinality(String),
    stream LowCardinality(String),
    execution_id String CODEC(ZSTD(1)),
    body String CODEC(ZSTD(3))
)
ENGINE = MergeTree
PARTITION BY toDate(timestamp)
ORDER BY (organization_id, box_id, timestamp)
TTL toDateTime(timestamp) + INTERVAL 3 DAY DELETE
SETTINGS index_granularity = 8192, ttl_only_drop_parts = 1;
