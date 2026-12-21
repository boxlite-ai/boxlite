PRAGMA journal_mode=WAL;
PRAGMA synchronous=FULL;

CREATE TABLE IF NOT EXISTS host (
    id INTEGER PRIMARY KEY CHECK(id=1),
    runner TEXT NOT NULL, stream INTEGER NOT NULL,
    rev INTEGER NOT NULL, draining INTEGER NOT NULL DEFAULT 0,
    seq INTEGER NOT NULL DEFAULT 0, acked INTEGER NOT NULL DEFAULT 0,
    cpu INTEGER NOT NULL DEFAULT 0 CHECK(cpu>=0),
    memory INTEGER NOT NULL DEFAULT 0 CHECK(memory>=0),
    disk INTEGER NOT NULL DEFAULT 0 CHECK(disk>=0)
) STRICT;

CREATE TABLE IF NOT EXISTS attempts (
    org TEXT NOT NULL, op TEXT NOT NULL, attempt INTEGER NOT NULL,
    box TEXT NOT NULL, binding BLOB NOT NULL, fingerprint TEXT NOT NULL,
    context BLOB NOT NULL, ack BLOB, accepted_seq INTEGER NOT NULL,
    terminal BLOB, kind TEXT, written INTEGER, expires INTEGER,
    result_id TEXT UNIQUE, digest BLOB,
    instance TEXT UNIQUE, run_epoch INTEGER,
    stopped INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY(org,op,attempt)
) STRICT;

CREATE INDEX IF NOT EXISTS deadlines ON attempts(expires) WHERE terminal IS NOT NULL;
CREATE TABLE IF NOT EXISTS capacity (seq INTEGER PRIMARY KEY, event BLOB NOT NULL) STRICT;
CREATE TABLE IF NOT EXISTS executions (
    instance TEXT NOT NULL, id TEXT NOT NULL, output BLOB NOT NULL,
    PRIMARY KEY(instance,id)
) STRICT;

-- Keyset pagination also checks the single acceptance per stream position.
CREATE UNIQUE INDEX IF NOT EXISTS acceptance_order
ON attempts(accepted_seq) WHERE ack IS NOT NULL;
