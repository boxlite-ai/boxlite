-- SPDX-License-Identifier: AGPL-3.0-only
-- Copyright (c) 2026 BoxLite AI
--
-- Dedicated database and table for Box runtime logs (main + non-TTY exec).
-- Isolated from the `otel` database so retention policies, privileges, and
-- partition pruning remain independent of platform telemetry.

CREATE DATABASE IF NOT EXISTS box_runtime;

CREATE TABLE IF NOT EXISTS `box_runtime`.`box_logs` (
    organization_id String,
    box_id String,
    epoch UInt32,
    seq UInt64,
    timestamp DateTime64(3, 'UTC') CODEC(Delta(8), ZSTD(1)),
    expires_at DateTime('UTC') CODEC(Delta(4), ZSTD(1)),
    source LowCardinality(String),
    stream LowCardinality(String),
    execution_id String,
    is_partial Bool,
    is_truncated Bool,
    gap_reason LowCardinality(String),
    dropped_records Nullable(UInt64),
    dropped_bytes Nullable(UInt64),
    body String CODEC(ZSTD(3)),

    INDEX idx_execution_id execution_id TYPE bloom_filter(0.01) GRANULARITY 4
) ENGINE = ReplacingMergeTree()
PARTITION BY toYYYYMMDD(expires_at)
PRIMARY KEY (organization_id, box_id, epoch, seq)
ORDER BY (organization_id, box_id, epoch, seq)
TTL expires_at DELETE
SETTINGS
    index_granularity = 8192,
    ttl_only_drop_parts = 1;
