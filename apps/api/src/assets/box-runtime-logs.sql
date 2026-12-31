-- SPDX-License-Identifier: AGPL-3.0-only
-- Copyright (c) 2026 BoxLite AI
-- Bind org and box after authorization. Fetch up to fetch_limit (limit + 1)
-- newest rows so the controller can report hasMore and return lines in
-- chronological order.
SELECT
    toUnixTimestamp64Milli(timestamp) AS timestamp_ms,
    source,
    stream,
    execution_id,
    body
FROM otel.box_log
WHERE organization_id = {org:String}
  AND box_id = {box:String}
  AND timestamp >= fromUnixTimestamp64Milli({from_ms:Int64})
  AND timestamp < fromUnixTimestamp64Milli({to_ms:Int64} + 1)
  AND timestamp > now64(9) - INTERVAL 3 DAY
  AND ({source:String} = '' OR source = {source:String})
  AND ({stream:String} = '' OR stream = {stream:String})
  AND ({execution_id:String} = '' OR execution_id = {execution_id:String})
ORDER BY timestamp DESC
LIMIT {fetch_limit:UInt16}
