-- The initial enrollment is immutable, even after expiry. A different key
-- requires a separately authorized rotation, never a second bootstrap.
CREATE TABLE IF NOT EXISTS runner_certificate (
    env text NOT NULL,
    pool_id text NOT NULL,
    request_id text NOT NULL,
    plan_id text NOT NULL REFERENCES scaling_plan(plan_id),
    vm_instance_id text NOT NULL,
    runner_id text NOT NULL,
    csr_sha256 text NOT NULL CHECK (csr_sha256 ~ '^[0-9a-f]{64}$'),
    issuer_id text NOT NULL CHECK (issuer_id ~ '^[0-9a-f]{64}$'),
    serial_number text NOT NULL,
    certificate text NOT NULL,
    certificate_chain text NOT NULL,
    issued_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    expires_at timestamptz NOT NULL,
    revoked_at timestamptz,
    PRIMARY KEY (env, request_id),
    UNIQUE (env, pool_id, vm_instance_id),
    UNIQUE (env, runner_id),
    UNIQUE (issuer_id, serial_number),
    FOREIGN KEY (env, pool_id) REFERENCES pool_control(env, pool_id),
    CHECK (expires_at > issued_at)
);
