-- Only an allocation change closes a period. A failed Start can advance
-- the run epoch while the original disk-only period remains open.
WITH boundary AS MATERIALIZED (
    SELECT box_id,usage_start_ms,usage_epoch,coalesce(usage_before_verify,state) AS state,
           CASE WHEN coalesce(usage_before_verify,state) <> $10
                THEN greatest(usage_start_ms,floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint)
           END AS end_ms
    FROM box_lifecycle
    WHERE org_id=$1::text::uuid AND box_id=$2 AND usage_start_ms IS NOT NULL
      AND coalesce(usage_before_verify,state) IN ('STARTED','STOPPED')
), changed AS (
    UPDATE box_lifecycle b SET state=$10,updated_at=clock_timestamp(),usage_before_verify=NULL,
        usage_start_ms=coalesce(c.end_ms,b.usage_start_ms),
        usage_epoch=CASE WHEN c.end_ms IS NULL THEN b.usage_epoch ELSE b.run_epoch END,
        usage_closed_ms=coalesce(c.end_ms,b.usage_closed_ms)
    FROM boundary c
    WHERE b.org_id=$1::text::uuid AND b.box_id=c.box_id AND b.runner_id=$3::text::uuid
      AND b.owner_version=$4 AND b.run_epoch=$5 AND b.operation_id=$6 AND b.instance_id=$7
      AND b.box_op_seq=$8 AND b.state=$9 AND NOT b.delete_requested AND b.region_id=$11
      -- A daily rollover that advances the boundary wins. Retry from its new start.
      AND b.usage_start_ms=c.usage_start_ms AND b.usage_epoch=c.usage_epoch
      AND coalesce(b.usage_before_verify,b.state)=c.state
      AND NOT EXISTS (SELECT FROM box_lifecycle_intent n WHERE n.org_id=b.org_id
                      AND n.box_id=b.box_id AND n.target_box_op_seq>b.box_op_seq)
    RETURNING b.org_id,b.box_id,b.region_id,b.instance_id,c.usage_epoch,c.usage_start_ms,c.state,
              b.spec_cpu_milli,b.spec_mem_mib,b.spec_disk_bytes,c.end_ms
)
