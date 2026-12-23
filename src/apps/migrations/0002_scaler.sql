-- Older binaries can continue to insert the six original columns.
-- Unscoped records never authorize cloud operations.
ALTER TABLE scaling_plan
    ADD COLUMN IF NOT EXISTS env text,
    ADD COLUMN IF NOT EXISTS pool_id text,
    ADD COLUMN IF NOT EXISTS action text,
    ADD COLUMN IF NOT EXISTS config_version bigint CHECK (config_version > 0),
    ADD COLUMN IF NOT EXISTS request_spec jsonb,
    ADD COLUMN IF NOT EXISTS target_instances jsonb,
    ADD COLUMN IF NOT EXISTS operation_id text,
    ADD COLUMN IF NOT EXISTS operation_group_id text,
    ADD COLUMN IF NOT EXISTS expires_at timestamptz,
    ADD COLUMN IF NOT EXISTS created_at timestamptz NOT NULL DEFAULT now(),
    ADD COLUMN IF NOT EXISTS updated_at timestamptz NOT NULL DEFAULT now(),
    ADD COLUMN IF NOT EXISTS summary jsonb NOT NULL DEFAULT '{}';
CREATE INDEX IF NOT EXISTS scaling_plan_open
    ON scaling_plan (env, pool_id, region_id, status)
    WHERE status NOT IN ('delivered','deleted','failed','cancelled','expired');

CREATE TABLE IF NOT EXISTS pool_control (
    env text NOT NULL CHECK (env ~ '^[a-z][a-z0-9-]{0,62}$'),
    region_id text NOT NULL CHECK (region_id ~ '^[a-z][a-z0-9-]{0,62}$'),
    pool_id text NOT NULL CHECK (pool_id = env || '-' || region_id || '-next'),
    PRIMARY KEY (env, pool_id),
    -- This value fences writes after handoff. It never grants or renews authority.
    writer_term text,
    revision bigint NOT NULL DEFAULT 1 CHECK (revision > 0),
    pause_state text NOT NULL DEFAULT 'active' CHECK (pause_state IN ('active','pausing','paused')),
    release_id text,
    pause_reason text,
    pause_request_id text,
    paused_at timestamptz,
    renew_until timestamptz,
    pause_tag text,
    pause_sha256 text,
    scale_in_suspended boolean NOT NULL DEFAULT false,
    suspend_until timestamptz,
    stable_candidate_tag text CHECK (stable_candidate_tag ~ '^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$'),
    stable_manifest_sha256 text CHECK (stable_manifest_sha256 ~ '^[a-f0-9]{64}$'),
    CHECK ((stable_candidate_tag IS NULL) = (stable_manifest_sha256 IS NULL)),
    CHECK ((pause_state = 'active' AND release_id IS NULL AND renew_until IS NULL)
        OR (pause_state <> 'active' AND release_id IS NOT NULL AND release_id <> ''
            AND pause_request_id IS NOT NULL AND paused_at IS NOT NULL AND renew_until IS NOT NULL))
);

-- The migration job supplies the deployment scope. A missing row after
-- initialization is a fault, never a reason for the controller to reset it.
CREATE OR REPLACE FUNCTION cp_init_next_pool(environment text, region text)
RETURNS void LANGUAGE sql AS $$
    INSERT INTO pool_control(env, region_id, pool_id)
    VALUES (environment, region, environment || '-' || region || '-next')
    ON CONFLICT (env, pool_id) DO NOTHING
$$;

-- Record the durable outcome in the same transaction as the change. Retain
-- operation IDs across leader changes and beyond the pause renewal deadline.
CREATE TABLE IF NOT EXISTS scaler_operation (
    env text NOT NULL,
    pool_id text NOT NULL,
    request_id text NOT NULL,
    actor text NOT NULL,
    command jsonb NOT NULL,
    result jsonb NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (env, pool_id, request_id),
    FOREIGN KEY (env, pool_id) REFERENCES pool_control(env, pool_id)
);

CREATE INDEX IF NOT EXISTS scaling_plan_history
    ON scaling_plan (env, pool_id, region_id, status, updated_at DESC)
    WHERE status IN ('deleted','delivered');
