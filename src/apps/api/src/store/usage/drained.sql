SELECT NOT EXISTS (
    SELECT FROM box_lifecycle b
    WHERE b.runner_id=$1::text::uuid AND (
        b.state NOT IN ('FAILED','DESTROYED') OR b.usage_start_ms IS NOT NULL
        OR EXISTS (SELECT FROM box_lifecycle_intent i
                   WHERE i.org_id=b.org_id AND i.box_id=b.box_id
                     AND i.terminal IS NULL AND i.target_box_op_seq IS NOT NULL)
        OR (b.state='DESTROYED' AND (
            b.usage_closed_ms IS NULL
            OR coalesce((SELECT max(end_ms) FROM usage_outbox WHERE box_id=b.box_id),
                        floor(extract(epoch FROM b.created_at)*1000)::bigint) <> b.usage_closed_ms
            OR EXISTS (
                SELECT FROM (
                    SELECT start_ms,lag(end_ms,1,floor(extract(epoch FROM b.created_at)*1000)::bigint)
                        OVER (ORDER BY start_ms) AS previous_end
                    FROM usage_outbox WHERE box_id=b.box_id
                ) intervals WHERE start_ms <> previous_end
            )
        ))
    )
)
