CREATE TABLE host_meta (
  id                     INTEGER PRIMARY KEY CHECK (id = 1),
  schema_version         INTEGER NOT NULL,
  boot_seq               INTEGER NOT NULL DEFAULT 0 CHECK (boot_seq >= 0),
  runner_id              TEXT NOT NULL,
  region_id              TEXT NOT NULL DEFAULT '',
  runner_process_id      TEXT NOT NULL DEFAULT '',
  stream_epoch           INTEGER NOT NULL,
  event_seq              INTEGER NOT NULL DEFAULT 0,
  acked_seq              INTEGER NOT NULL DEFAULT 0,
  last_attached_seq      INTEGER NOT NULL DEFAULT 0,
  control_version        INTEGER NOT NULL DEFAULT 0,
  draining               INTEGER NOT NULL DEFAULT 0 CHECK (draining IN (0, 1)),
  retiring               INTEGER NOT NULL DEFAULT 0 CHECK (retiring IN (0, 1)),
  allocated_cpu_milli    INTEGER NOT NULL DEFAULT 0 CHECK (allocated_cpu_milli >= 0),
  allocated_mem_mib      INTEGER NOT NULL DEFAULT 0 CHECK (allocated_mem_mib >= 0),
  allocated_disk_bytes   INTEGER NOT NULL DEFAULT 0 CHECK (allocated_disk_bytes >= 0),
  created_at_ms          INTEGER NOT NULL
) STRICT;

CREATE TABLE operation (
  org_id                  TEXT NOT NULL,
  operation_id            TEXT NOT NULL,
  kind                    TEXT CHECK (kind IN ('CREATE', 'START', 'STOP', 'DESTROY')),
  box_id                  TEXT,
  box_version             INTEGER NOT NULL DEFAULT 0,
  owner_version           INTEGER NOT NULL DEFAULT 0,
  input_fingerprint       TEXT,
  input_bytes             BLOB,
  prior_state             TEXT NOT NULL DEFAULT '',
  dispatch_token          TEXT,
  hold_id                 TEXT NOT NULL DEFAULT '',
  reserved_cpu_milli      INTEGER NOT NULL DEFAULT 0,
  reserved_mem_mib        INTEGER NOT NULL DEFAULT 0,
  reserved_disk_bytes     INTEGER NOT NULL DEFAULT 0,
  accepted_attempt_no     INTEGER,
  accepted_seq            INTEGER,
  accepted_at_ms          INTEGER,
  closed_through_attempt  INTEGER NOT NULL DEFAULT 0,
  closed_at_ms            INTEGER,
  run_epoch               INTEGER,
  instance_id             TEXT,
  outcome                 TEXT CHECK (outcome IN ('SUCCEEDED', 'FAILED')),
  error_code              TEXT,
  last_fail_status        TEXT,
  result_id               TEXT UNIQUE,
  result_version          INTEGER,
  result_bytes            BLOB,
  result_at_ms            INTEGER,
  result_confirmed_ms     INTEGER,
  release_seq             INTEGER,
  PRIMARY KEY (org_id, operation_id)
) STRICT;

CREATE INDEX operation_pending_result ON operation (result_at_ms)
  WHERE result_bytes IS NOT NULL;
CREATE INDEX operation_inflight_create ON operation (accepted_at_ms)
  WHERE accepted_attempt_no IS NOT NULL AND outcome IS NULL AND kind IN ('CREATE', 'START');
CREATE UNIQUE INDEX operation_inflight_box ON operation (box_id)
  WHERE accepted_attempt_no IS NOT NULL AND outcome IS NULL;
CREATE INDEX operation_inflight_create_reserved ON operation (reserved_cpu_milli, reserved_mem_mib, reserved_disk_bytes)
  WHERE accepted_attempt_no IS NOT NULL AND outcome IS NULL AND kind = 'CREATE';
CREATE INDEX operation_by_box ON operation (box_id, accepted_at_ms DESC);
CREATE INDEX operation_by_run ON operation (instance_id, run_epoch, kind);

CREATE TABLE instance (
  box_id                  TEXT PRIMARY KEY,
  org_id                  TEXT NOT NULL,
  instance_id             TEXT NOT NULL UNIQUE,
  owner_version           INTEGER NOT NULL,
  box_version             INTEGER NOT NULL,
  run_epoch               INTEGER NOT NULL,
  state                   TEXT NOT NULL CHECK (state IN
                            ('PENDING_VERIFY', 'STARTING', 'STARTED', 'STOPPING', 'STOPPED', 'CLEANING', 'EXITED')),
  spec_cpu_milli          INTEGER NOT NULL DEFAULT 0,
  spec_mem_mib            INTEGER NOT NULL DEFAULT 0,
  allocated_cpu_milli     INTEGER NOT NULL DEFAULT 0,
  allocated_mem_mib       INTEGER NOT NULL DEFAULT 0,
  allocated_disk_bytes    INTEGER NOT NULL DEFAULT 0,
  auto_stop_idle_ms       INTEGER NOT NULL DEFAULT 0,
  updated_at_ms           INTEGER NOT NULL
) STRICT;

CREATE TABLE run (
  instance_id             TEXT NOT NULL,
  run_epoch               INTEGER NOT NULL,
  box_id                  TEXT NOT NULL,
  started_at_ms           INTEGER NOT NULL,
  exited_at_ms            INTEGER,
  exit_reason             TEXT,
  image_digest            TEXT,
  PRIMARY KEY (instance_id, run_epoch)
) STRICT;
CREATE INDEX run_pending_digest ON run (started_at_ms) WHERE image_digest IS NULL;

CREATE TABLE capacity_event (
  seq                     INTEGER PRIMARY KEY,
  runner_process_id       TEXT NOT NULL,
  kind                    TEXT NOT NULL CHECK (kind IN ('OCCUPY', 'RELEASE')),
  org_id                  TEXT NOT NULL,
  operation_id            TEXT NOT NULL,
  attempt_no              INTEGER NOT NULL,
  hold_id                 TEXT NOT NULL,
  box_id                  TEXT NOT NULL,
  cpu_milli               INTEGER NOT NULL,
  mem_mib                 INTEGER NOT NULL,
  disk_bytes              INTEGER NOT NULL,
  event_bytes             INTEGER NOT NULL,
  created_at_ms           INTEGER NOT NULL
) STRICT;

CREATE TABLE cleanup_intent (
  org_id                  TEXT NOT NULL,
  operation_id            TEXT NOT NULL,
  attempt_no              INTEGER NOT NULL,
  box_id                  TEXT NOT NULL,
  instance_id             TEXT NOT NULL,
  runner_process_id       TEXT NOT NULL,
  reason                  TEXT NOT NULL CHECK (reason IN ('DESTROY', 'CREATE_FAILED', 'START_FAILED')),
  state                   TEXT NOT NULL CHECK (state IN ('PENDING', 'IN_PROGRESS', 'DONE')),
  last_fail_status        TEXT,
  residual_cpu_milli      INTEGER NOT NULL DEFAULT 0,
  residual_mem_mib        INTEGER NOT NULL DEFAULT 0,
  residual_disk_bytes     INTEGER NOT NULL DEFAULT 0,
  created_at_ms           INTEGER NOT NULL,
  done_at_ms              INTEGER,
  release_seq             INTEGER,
  PRIMARY KEY (org_id, operation_id)
) STRICT;
CREATE INDEX cleanup_intent_open ON cleanup_intent (instance_id) WHERE state <> 'DONE';

CREATE TABLE box_tombstone (
  box_id                  TEXT PRIMARY KEY,
  org_id                  TEXT NOT NULL,
  instance_id             TEXT NOT NULL,
  destroyed_by_operation  TEXT NOT NULL,
  destroyed_at_ms         INTEGER NOT NULL
) STRICT;
CREATE INDEX box_tombstone_age ON box_tombstone (destroyed_at_ms);
