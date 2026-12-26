-- One open allocation per formal Box. Keep the original specification when
-- only disk is billed, so a later Start can resume the full allocation.
ALTER TABLE box_lifecycle
    ADD COLUMN usage_start_ms bigint,
    ADD COLUMN usage_epoch bigint,
    ADD COLUMN spec_cpu_milli bigint,
    ADD COLUMN spec_mem_mib bigint,
    ADD COLUMN spec_disk_bytes bigint,
    ADD COLUMN usage_closed_ms bigint,
    -- A failed Delete hides the live state until cleanup confirms destruction.
    ADD COLUMN usage_before_delete text,
    ADD CONSTRAINT usage_delete_pending CHECK (usage_before_delete IS NULL OR
        (state='PENDING_VERIFY' AND delete_requested AND usage_start_ms IS NOT NULL
         AND usage_before_delete IN ('STARTED','STOPPED'))),
    ADD CONSTRAINT usage_open_spec CHECK (usage_start_ms IS NULL OR
        (usage_start_ms > 0 AND usage_epoch > 0 AND spec_cpu_milli > 0 AND
         spec_mem_mib > 0 AND spec_disk_bytes > 0 AND instance_id <> '') IS TRUE);

CREATE INDEX usage_rollover_due ON box_lifecycle (usage_start_ms, box_id)
    WHERE usage_start_ms IS NOT NULL AND state IN ('STARTED','STOPPED');

-- Store exact units through delivery. One immutable interval can be sent
-- again after a lost response using the same v1 event key.
CREATE TABLE usage_outbox (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    org_id uuid NOT NULL,
    box_id varchar(12) NOT NULL,
    region_id text NOT NULL,
    instance_id text NOT NULL,
    run_epoch bigint NOT NULL CHECK (run_epoch > 0),
    start_ms bigint NOT NULL,
    end_ms bigint NOT NULL CHECK (end_ms - start_ms BETWEEN 1 AND 3888000000),
    cpu_milli bigint NOT NULL CHECK (cpu_milli >= 0),
    mem_mib bigint NOT NULL CHECK (mem_mib >= 0),
    disk_bytes bigint NOT NULL CHECK (disk_bytes > 0),
    created_at timestamptz NOT NULL DEFAULT statement_timestamp(),
    available_at timestamptz DEFAULT statement_timestamp(),
    claim uuid,
    attempts integer NOT NULL DEFAULT 0,
    delivered_at timestamptz,
    CHECK ((delivered_at IS NULL) = (available_at IS NOT NULL)),
    UNIQUE (box_id, start_ms)
);
CREATE INDEX usage_delivery_due ON usage_outbox (available_at, id) WHERE available_at IS NOT NULL;

-- All API replicas and regions in one environment share this primary.
CREATE TABLE commerce_task (
    task text PRIMARY KEY,
    available_at timestamptz NOT NULL DEFAULT statement_timestamp(),
    claim uuid,
    generation bigint NOT NULL DEFAULT 0,
    negative_orgs text[] NOT NULL DEFAULT '{}'
);
INSERT INTO commerce_task(task) VALUES ('balances'), ('allocations');
