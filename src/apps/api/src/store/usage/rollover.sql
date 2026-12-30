WITH due AS MATERIALIZED (
    SELECT b.box_id,b.instance_id,b.usage_epoch,b.usage_start_ms,
           floor(extract(epoch FROM statement_timestamp()) * 1000)::bigint AS end_ms
    FROM box_lifecycle b
    WHERE b.usage_start_ms IS NOT NULL AND b.state IN ('STARTED','STOPPED')
      AND b.usage_start_ms <= floor(extract(epoch FROM statement_timestamp()) * 1000)::bigint - 86400000
      AND NOT EXISTS (SELECT FROM box_lifecycle_intent i
                      WHERE i.org_id=b.org_id AND i.box_id=b.box_id AND i.target_box_op_seq>b.box_op_seq)
    ORDER BY b.usage_start_ms,b.box_id LIMIT $1
    FOR NO KEY UPDATE OF b SKIP LOCKED
), changed AS (
    UPDATE box_lifecycle b SET usage_start_ms=d.end_ms,usage_closed_ms=d.end_ms
    FROM due d
    WHERE b.box_id=d.box_id AND b.instance_id=d.instance_id AND b.usage_epoch=d.usage_epoch
      AND b.usage_start_ms=d.usage_start_ms
    RETURNING b.org_id,b.box_id,b.region_id,b.instance_id,b.usage_epoch,d.usage_start_ms,b.state,
              b.spec_cpu_milli,b.spec_mem_mib,b.spec_disk_bytes,d.end_ms
)
