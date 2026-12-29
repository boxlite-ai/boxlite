-- SPDX-License-Identifier: AGPL-3.0-only
-- Copyright (c) 2026 BoxLite AI
-- Bind org and box after authorization. A retry repeats the exact same row.
WITH samples AS
(
    SELECT DISTINCT *
    FROM otel.box_metric
    WHERE organization_id = {org:String} AND box_id = {box:String}
      AND timestamp >= fromUnixTimestamp64Milli({from_ms:Int64})
      AND timestamp < fromUnixTimestamp64Milli({to_ms:Int64})
      AND timestamp > now64(3) - INTERVAL 7 DAY
),
pairs AS
(
    SELECT *,
        toUnixTimestamp64Milli(timestamp) - toUnixTimestamp64Milli(lagInFrame(timestamp, 1, timestamp) OVER w) AS elapsed_ms,
        lagInFrame(network_bytes_sent) OVER w AS previous_rx,
        lagInFrame(network_bytes_received) OVER w AS previous_tx
    FROM samples
    WINDOW w AS (ORDER BY timestamp ROWS BETWEEN 1 PRECEDING AND CURRENT ROW)
),
rates AS
(
SELECT timestamp, cpu_percent, memory_bytes, memory_total_bytes, disk_used_bytes, disk_total_bytes,
    if(elapsed_ms BETWEEN 1 AND 60000 AND network_bytes_sent >= previous_rx,
       (network_bytes_sent - previous_rx) / (elapsed_ms / 1000.), NULL) AS rx_bytes_per_second,
    if(elapsed_ms BETWEEN 1 AND 60000 AND network_bytes_received >= previous_tx,
       (network_bytes_received - previous_tx) / (elapsed_ms / 1000.), NULL) AS tx_bytes_per_second
FROM pairs
)
SELECT
    toUnixTimestamp64Milli(max(timestamp)) AS timestamp_ms,
    avgOrNull(cpu_percent) AS cpu_percent,
    max(rates.cpu_percent) AS peak_cpu_percent,
    round(avgOrNull(memory_bytes)) AS memory_bytes,
    max(rates.memory_bytes) AS peak_memory_bytes,
    argMax(memory_total_bytes, timestamp) AS memory_total_bytes,
    argMax(disk_used_bytes, timestamp) AS disk_used_bytes,
    argMax(disk_total_bytes, timestamp) AS disk_total_bytes,
    avgOrNull(rx_bytes_per_second) AS rx_bytes_per_second,
    avgOrNull(tx_bytes_per_second) AS tx_bytes_per_second
FROM rates
GROUP BY intDiv(toUnixTimestamp64Milli(timestamp), multiIf(
    {to_ms:Int64} - {from_ms:Int64} <= 21600000, 1,
    {to_ms:Int64} - {from_ms:Int64} <= 86400000, 300000,
    1800000))
ORDER BY timestamp_ms
