-- Namespace `auth` (gallery-auth): users, credentials, sessions, devices, audit.
-- Secrets are never stored in clear: session ids, access tokens, pairing codes,
-- invitation tokens and recovery codes are stored as SHA-256 (BLOB of 32 bytes).

CREATE TABLE users (
    id                 INTEGER PRIMARY KEY AUTOINCREMENT,
    username           TEXT    NOT NULL CHECK (username <> ''),
    username_key       TEXT    NOT NULL UNIQUE,      -- gallery_types::tags::name_key(username)
    display_name       TEXT    NOT NULL,
    role               TEXT    NOT NULL CHECK (role IN ('admin', 'editor', 'viewer')),
    webauthn_user_id   BLOB    NOT NULL UNIQUE CHECK (length(webauthn_user_id) BETWEEN 16 AND 64),
    password_hash      TEXT,                         -- PHC string (Argon2id)
    pepper_version     INTEGER,                      -- pepper used for password_hash
    totp_secret        BLOB,
    totp_enabled_at    INTEGER,
    totp_last_step     INTEGER,                      -- last accepted time step (reuse rejection)
    invitation_hash    BLOB UNIQUE CHECK (invitation_hash IS NULL OR length(invitation_hash) = 32),
    invitation_expires INTEGER,
    enrolled_at        INTEGER,                      -- NULL while an invitation is pending
    disabled_at        INTEGER,
    created_at         INTEGER NOT NULL,
    updated_at         INTEGER NOT NULL,
    CHECK ((password_hash IS NULL) = (pepper_version IS NULL)),
    CHECK ((totp_enabled_at IS NULL) OR (totp_secret IS NOT NULL)),
    CHECK ((invitation_hash IS NULL) = (invitation_expires IS NULL))
) STRICT;

CREATE TABLE passkeys (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id       INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    credential_id BLOB    NOT NULL UNIQUE,
    name          TEXT    NOT NULL,
    passkey_json  TEXT    NOT NULL CHECK (json_valid(passkey_json)), -- serialized webauthn-rs Passkey
    backed_up     INTEGER NOT NULL DEFAULT 0 CHECK (backed_up IN (0, 1)),
    created_at    INTEGER NOT NULL,
    last_used_at  INTEGER
) STRICT;

CREATE INDEX passkeys_user ON passkeys (user_id);

CREATE TABLE recovery_codes (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    code_hash  BLOB    NOT NULL CHECK (length(code_hash) = 32),
    created_at INTEGER NOT NULL,
    used_at    INTEGER,
    UNIQUE (user_id, code_hash)
) STRICT;

CREATE TABLE sessions (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id             INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    token_hash          BLOB    NOT NULL UNIQUE CHECK (length(token_hash) = 32),
    created_at          INTEGER NOT NULL,
    last_seen_at        INTEGER NOT NULL,
    idle_expires_at     INTEGER NOT NULL,
    absolute_expires_at INTEGER NOT NULL,
    reauth_at           INTEGER NOT NULL,            -- last strong authentication
    user_agent          TEXT,
    ip                  TEXT,
    revoked_at          INTEGER
) STRICT;

CREATE INDEX sessions_user ON sessions (user_id);
CREATE INDEX sessions_expiry ON sessions (absolute_expires_at);

CREATE TABLE devices (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id             INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    name                TEXT    NOT NULL,
    platform            TEXT    NOT NULL CHECK (platform IN ('android', 'ios', 'other')),
    public_key_jwk      TEXT    NOT NULL CHECK (json_valid(public_key_jwk)),
    jkt                 TEXT    NOT NULL UNIQUE,     -- RFC 7638 SHA-256 thumbprint, base64url
    scopes_json         TEXT    NOT NULL CHECK (json_valid(scopes_json) AND json_type(scopes_json) = 'array'),
    attestation_json    TEXT CHECK (attestation_json IS NULL OR json_valid(attestation_json)),
    sync_cursor         TEXT,                        -- opaque client cursor from POST /sync/assets
    staging_quota_bytes INTEGER CHECK (staging_quota_bytes IS NULL OR staging_quota_bytes >= 0),
    created_at          INTEGER NOT NULL,
    last_seen_at        INTEGER,
    revoked_at          INTEGER
) STRICT;

CREATE INDEX devices_user ON devices (user_id);

-- Short-lived opaque access tokens of devices (bound to devices.jkt).
CREATE TABLE device_tokens (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    device_id  INTEGER NOT NULL REFERENCES devices (id) ON DELETE CASCADE,
    token_hash BLOB    NOT NULL UNIQUE CHECK (length(token_hash) = 32),
    issued_at  INTEGER NOT NULL,
    expires_at INTEGER NOT NULL CHECK (expires_at > issued_at)
) STRICT;

CREATE INDEX device_tokens_device ON device_tokens (device_id);
CREATE INDEX device_tokens_expiry ON device_tokens (expires_at);

CREATE TABLE pairings (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id     INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    code_hash   BLOB    NOT NULL UNIQUE CHECK (length(code_hash) = 32),
    scopes_json TEXT    NOT NULL CHECK (json_valid(scopes_json) AND json_type(scopes_json) = 'array'),
    created_at  INTEGER NOT NULL,
    expires_at  INTEGER NOT NULL CHECK (expires_at > created_at),
    used_at     INTEGER,
    device_id   INTEGER REFERENCES devices (id) ON DELETE SET NULL
) STRICT;

CREATE TABLE audit_log (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    at           INTEGER NOT NULL,
    user_id      INTEGER REFERENCES users (id) ON DELETE SET NULL,
    device_id    INTEGER REFERENCES devices (id) ON DELETE SET NULL,
    action       TEXT    NOT NULL,
    target       TEXT,
    ip           TEXT,
    success      INTEGER NOT NULL CHECK (success IN (0, 1)),
    details_json TEXT CHECK (details_json IS NULL OR json_valid(details_json))
) STRICT;

CREATE INDEX audit_log_at ON audit_log (at, id);
CREATE INDEX audit_log_user ON audit_log (user_id, at);
CREATE INDEX audit_log_action ON audit_log (action, at);
