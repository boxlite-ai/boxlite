-- The same boundary closes the old allocation and opens its successor.
-- generate_series emits no row for a transition within the same millisecond.
, closed AS (
    INSERT INTO usage_outbox
        (org_id,box_id,region_id,instance_id,run_epoch,start_ms,end_ms,cpu_milli,mem_mib,disk_bytes)
    SELECT c.org_id, c.box_id, c.region_id, c.instance_id, c.usage_epoch, part,
           least(part + 3888000000,c.end_ms),
           CASE WHEN c.state='STARTED' THEN c.spec_cpu_milli ELSE 0 END,
           CASE WHEN c.state='STARTED' THEN c.spec_mem_mib ELSE 0 END,
           c.spec_disk_bytes
    FROM changed c
    CROSS JOIN LATERAL generate_series(c.usage_start_ms,c.end_ms-1,3888000000) AS part
)
