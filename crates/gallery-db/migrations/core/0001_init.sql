-- Namespace `core` (gallery-db): settings, job queue, change log.
--
-- Conventions for every namespace (DESIGN.md §4):
--   * every table is STRICT; booleans are INTEGER CHECK (x IN (0, 1));
--   * instants are INTEGER unix milliseconds (UTC); NULL means unset, never 0;
--   * row ids are INTEGER PRIMARY KEY AUTOINCREMENT (never reused);
--   * JSON columns carry CHECK (json_valid(...)).
-- `schema_migrations` itself is created by the migration runner.

CREATE TABLE settings (
    key        TEXT    NOT NULL PRIMARY KEY,
    value_json TEXT    NOT NULL CHECK (json_valid(value_json)),
    updated_at INTEGER NOT NULL
) STRICT;

-- Job queue. One row per (kind, key): enqueueing an existing key re-arms it instead of
-- adding a duplicate. A worker claims a row through the writer by setting
-- state = 'running' with a lease; completion happens in the same transaction as the
-- handler's effects.
CREATE TABLE jobs (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    kind         TEXT    NOT NULL CHECK (kind <> ''),
    key          TEXT    NOT NULL,
    state        TEXT    NOT NULL DEFAULT 'queued'
                         CHECK (state IN ('queued', 'running', 'done', 'failed', 'cancelled')),
    priority     INTEGER NOT NULL DEFAULT 0,          -- higher runs first
    attempts     INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    claim_seq    INTEGER NOT NULL DEFAULT 0,          -- bumped by every claim; never reset
    max_attempts INTEGER NOT NULL DEFAULT 5 CHECK (max_attempts >= 1),
    run_after    INTEGER NOT NULL,                    -- not before (unix ms)
    lease_owner  TEXT,                                -- worker identity while running
    lease_until  INTEGER,                             -- lease expiry while running
    rerun        INTEGER NOT NULL DEFAULT 0 CHECK (rerun IN (0, 1)), -- re-enqueued while running
    payload_json TEXT    NOT NULL DEFAULT '{}' CHECK (json_valid(payload_json)),
    error        TEXT,                                -- last failure message
    created_at   INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL,
    finished_at  INTEGER,
    UNIQUE (kind, key),
    CHECK ((state = 'running') = (lease_until IS NOT NULL AND lease_owner IS NOT NULL))
) STRICT;

CREATE INDEX jobs_claim ON jobs (kind, priority DESC, run_after, id) WHERE state = 'queued';
CREATE INDEX jobs_lease ON jobs (lease_until) WHERE state = 'running';
CREATE INDEX jobs_state ON jobs (state, updated_at);

-- Change log: one row per mutation of an entity, written in the mutation's transaction.
-- entity values: gallery_types::ChangeEntity; op: gallery_types::ChangeOp.
CREATE TABLE change_log (
    seq       INTEGER PRIMARY KEY AUTOINCREMENT,
    entity    TEXT    NOT NULL,
    entity_id INTEGER NOT NULL,
    op        TEXT    NOT NULL CHECK (op IN ('insert', 'update', 'delete')),
    at        INTEGER NOT NULL
) STRICT;

CREATE INDEX change_log_entity ON change_log (entity, entity_id, seq);
