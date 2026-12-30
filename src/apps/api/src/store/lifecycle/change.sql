-- Wait for an in-flight daily write, then use its latest boundary. The
-- intent and owner checks fence duplicate results and stale execution epochs.
WITH current_box AS MATERIALIZED (
    SELECT b.org_id,b.box_id,b.region_id,b.instance_id,b.usage_epoch,b.usage_start_ms,
           coalesce(b.usage_before_verify,b.state) AS state,
           b.spec_cpu_milli,b.spec_mem_mib,b.spec_disk_bytes,
           i.operation_id,i.target_box_op_seq,i.desired_state='DESTROYED' AS deleting,
           CASE WHEN $10=i.desired_state THEN greatest(b.usage_start_ms,
               floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint) END AS end_ms
    FROM box_lifecycle_intent i JOIN box_lifecycle b
      ON b.org_id=i.org_id AND b.box_id=i.box_id AND b.operation_id=i.creation_operation_id
    WHERE i.org_id=$1::text::uuid AND i.box_id=$2 AND i.operation_id=$3 AND i.request_hash=$4
      AND i.terminal IS NULL AND i.target_box_op_seq=$5 AND b.box_op_seq=i.target_box_op_seq-1
      AND b.runner_id=$6::text::uuid AND b.owner_version=$7 AND b.instance_id=$8 AND b.run_epoch=$9
      AND b.operation_id=$15 AND b.region_id=$16 AND b.delete_requested=$17
      AND b.usage_start_ms IS NOT NULL
      AND ((NOT $17 AND b.state IN ('STARTED','STOPPED'))
        OR ($17 AND b.state='PENDING_VERIFY' AND b.usage_before_verify IS NOT NULL
            AND i.desired_state='DESTROYED'))
    FOR NO KEY UPDATE OF b
), changed AS (
    UPDATE box_lifecycle b SET box_op_seq=c.target_box_op_seq,state=$10,run_epoch=$11,
        delete_requested=c.deleting,updated_at=clock_timestamp(),
        usage_before_verify=CASE WHEN $10='PENDING_VERIFY' THEN c.state END,
        image_digest=coalesce(b.image_digest,$14),
        image_size_bytes=CASE WHEN b.image_digest IS NULL AND $14 IS NOT NULL THEN $18
                              ELSE b.image_size_bytes END,
        usage_start_ms=CASE WHEN c.end_ms IS NULL THEN b.usage_start_ms
                            WHEN $10 <> 'DESTROYED' THEN c.end_ms END,
        usage_epoch=CASE WHEN c.end_ms IS NULL THEN b.usage_epoch
                         WHEN $10 <> 'DESTROYED' THEN $11 END,
        usage_closed_ms=coalesce(c.end_ms,b.usage_closed_ms)
    FROM current_box c
    -- The locked CTE has the post-wait boundary. The UPDATE's initial
    -- snapshot can still contain the pre-wait value of usage_start_ms.
    WHERE b.box_id=c.box_id
    RETURNING c.*
)
