-- Apply once to the new pool's schema. Old-pool tables and credentials stay unchanged.
CREATE TABLE box_lifecycle (
    box_id varchar(12) PRIMARY KEY CHECK (box_id ~ '^[a-zA-Z0-9]{12}$'),
    org_id uuid NOT NULL,
    operation_id text NOT NULL CHECK (operation_id <> ''),
    request_hash text NOT NULL CHECK (request_hash <> ''),
    attempt_no bigint NOT NULL CHECK (attempt_no BETWEEN 1 AND 4294967295),
    creation_result_id text NOT NULL CHECK (creation_result_id <> ''),
    creation_result_hash text NOT NULL CHECK (creation_result_hash <> ''),
    -- Retain the original response independently of later lifecycle transitions.
    creation_response bytea NOT NULL,
    region_id text NOT NULL,
    runner_id uuid NOT NULL,
    owner_version bigint NOT NULL CHECK (owner_version >= 0),
    box_version bigint NOT NULL CHECK (box_version >= 0),
    run_epoch bigint NOT NULL CHECK (run_epoch >= 0),
    instance_id text,
    state text NOT NULL,
    delete_requested boolean NOT NULL DEFAULT false,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL
);
CREATE UNIQUE INDEX box_creation_once ON box_lifecycle (org_id, operation_id);
CREATE INDEX box_runner_state ON box_lifecycle (runner_id, state);

-- Stop/Delete can be accepted before the first lifecycle row exists.
CREATE TABLE box_lifecycle_intent (
    org_id uuid NOT NULL,
    box_id varchar(12) NOT NULL CHECK (box_id ~ '^[a-zA-Z0-9]{12}$'),
    operation_id text NOT NULL,
    creation_operation_id text NOT NULL,
    desired_state text NOT NULL CHECK (desired_state IN ('STOPPED', 'DESTROYED')),
    target_version bigint NOT NULL CHECK (target_version > 0),
    PRIMARY KEY (org_id, box_id, operation_id),
    UNIQUE (org_id, box_id, target_version)
);

CREATE TABLE scaling_plan (
    plan_id text PRIMARY KEY,
    request_id text UNIQUE NOT NULL,
    region_id text NOT NULL,
    target_count bigint NOT NULL CHECK (target_count >= 0),
    status text NOT NULL,
    revision bigint NOT NULL CHECK (revision >= 0)
);
