-- One ordinary MVCC read, including an explicit cutoff for the empty set.
-- Read one past the receiver limit to distinguish an exact fit from truncation.
SELECT floor(extract(epoch FROM statement_timestamp()) * 1000)::bigint AS as_of,
       b.org_id::text,b.box_id,b.region_id,b.usage_start_ms AS start_ms,
       b.state IN ('STARTED','STOPPED') AND b.owner_version > 0 AND b.instance_id IS NOT NULL
           AND b.usage_epoch > 0 AND NOT b.delete_requested AS verified,
       CASE WHEN b.state='STOPPED' THEN 0 ELSE b.spec_cpu_milli END AS cpu_milli,
       CASE WHEN b.state='STOPPED' THEN 0 ELSE b.spec_mem_mib END AS mem_mib,
       b.spec_disk_bytes AS disk_bytes
FROM (VALUES (1)) AS cutoff(n) LEFT JOIN (
    SELECT * FROM box_lifecycle WHERE state NOT IN ('FAILED','DESTROYED') OR usage_start_ms IS NOT NULL
    LIMIT $1
) b ON TRUE
