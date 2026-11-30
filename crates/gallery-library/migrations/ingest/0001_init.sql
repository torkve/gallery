-- Namespace `ingest` (gallery-library ingest package, phase 3b): placement journal,
-- verified upload digests, reconcile skip list. Applied after `library`.

-- Placement journal (crash safety of the import pipeline, DESIGN.md §7.1 steps 4–5).
-- A row is committed before a staged file is linked into the library tree and deleted
-- in the transaction that inserts the media row, so a row that survives a crash names
-- a file that may sit in the tree without a database row. Recovery rolls such imports
-- forward from `plan_json` once the owning process is gone (its instance lock file is
-- no longer locked), accepting the target only when it is the staged inode.
-- UNIQUE(sha256) makes concurrent imports of the same content (server and CLI) exclude
-- each other across processes.
CREATE TABLE ingest_journal (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    instance     TEXT    NOT NULL,                 -- importing process (instance lock id)
    root_id      INTEGER NOT NULL REFERENCES roots (id),
    rel_path     TEXT    NOT NULL CHECK (rel_path <> '' AND substr(rel_path, 1, 1) <> '/'),
    sha256       BLOB    NOT NULL UNIQUE CHECK (length(sha256) = 32),
    staging_path TEXT    NOT NULL,                 -- absolute path of the staged source
    staging_dev  INTEGER NOT NULL,
    staging_ino  INTEGER NOT NULL,
    upload_id    INTEGER REFERENCES uploads (id) ON DELETE SET NULL,
    plan_json    TEXT    NOT NULL CHECK (json_valid(plan_json)),
    attempts     INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    created_at   INTEGER NOT NULL,
    UNIQUE (root_id, rel_path)
) STRICT;

-- MD5 of a completely received upload, computed in the same streaming pass that
-- verified its SHA-256 (uploads.state = 'received').
CREATE TABLE upload_digests (
    upload_id   INTEGER PRIMARY KEY REFERENCES uploads (id) ON DELETE CASCADE,
    md5         BLOB    NOT NULL CHECK (length(md5) = 16),
    verified_at INTEGER NOT NULL
) STRICT;

-- Files in a library tree the reconcile job looked at and did not import (ignored
-- content, unsupported format). They are skipped while size and mtime are unchanged,
-- so a reconcile pass does not hash them again.
CREATE TABLE reconcile_skips (
    root_id    INTEGER NOT NULL REFERENCES roots (id) ON DELETE CASCADE,
    rel_path   TEXT    NOT NULL,
    size       INTEGER NOT NULL,
    mtime      INTEGER,
    reason     TEXT    NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (root_id, rel_path)
) STRICT, WITHOUT ROWID;
