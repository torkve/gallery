-- Namespace `phone_people` 0002 (security hardening): credentials die with the
-- authority behind them, inside the transaction that ends it, whatever code path ends
-- it (HTTP, `gallery user …`, a later feature). Applied last, so every table below
-- exists. See docs/SECURITY.md "Credential lifecycle".

-- 1. Upload tokens. They authorise HEAD/PATCH/finish alone (no DPoP, no cookie), so
--    they must not outlive what issued them.

-- A revoked device's open uploads lose their tokens.
CREATE TRIGGER upload_tokens_device_revoked
AFTER UPDATE OF revoked_at ON devices
WHEN NEW.revoked_at IS NOT NULL AND OLD.revoked_at IS NULL
BEGIN
    UPDATE uploads SET token_hash = NULL
     WHERE device_id = NEW.id AND token_hash IS NOT NULL;
END;

-- A user who can no longer upload (disabled, demoted below editor, credentials reset)
-- loses every upload token, from browsers and devices alike.
CREATE TRIGGER upload_tokens_user_lost_authority
AFTER UPDATE OF disabled_at, role, enrolled_at ON users
WHEN (NEW.disabled_at IS NOT NULL AND OLD.disabled_at IS NULL)
  OR (NEW.role = 'viewer' AND OLD.role <> 'viewer')
  OR (NEW.enrolled_at IS NULL AND OLD.enrolled_at IS NOT NULL)
BEGIN
    UPDATE uploads SET token_hash = NULL
     WHERE user_id = NEW.id AND token_hash IS NOT NULL;
END;

-- A browser-issued token (device_id IS NULL) dies with any revocation of a session of
-- its user — logout, revocation from the session list, password change, role change.
-- Uploads are not bound to one session, so this is per user; an interrupted upload is
-- resumed by asking `POST /uploads` again (same id, fresh token).
CREATE TRIGGER upload_tokens_session_revoked
AFTER UPDATE OF revoked_at ON sessions
WHEN NEW.revoked_at IS NOT NULL AND OLD.revoked_at IS NULL
BEGIN
    UPDATE uploads SET token_hash = NULL
     WHERE user_id = NEW.user_id AND device_id IS NULL AND token_hash IS NOT NULL;
END;

-- 2. Nothing is written for a revoked device. A request authenticated just before the
--    device was unpaired must not recreate rows after the revocation cleanup ran: the
--    check runs in the writing transaction itself. The error text `device_revoked` is
--    mapped to `401 device_revoked`.

CREATE TRIGGER revoked_device_no_upload
BEFORE INSERT ON uploads
WHEN NEW.device_id IS NOT NULL
 AND (SELECT revoked_at FROM devices WHERE id = NEW.device_id) IS NOT NULL
BEGIN
    SELECT RAISE(ABORT, 'device_revoked');
END;

CREATE TRIGGER revoked_device_no_upload_token
BEFORE UPDATE OF token_hash ON uploads
WHEN NEW.token_hash IS NOT NULL AND NEW.device_id IS NOT NULL
 AND (SELECT revoked_at FROM devices WHERE id = NEW.device_id) IS NOT NULL
BEGIN
    SELECT RAISE(ABORT, 'device_revoked');
END;

CREATE TRIGGER revoked_device_no_link
BEFORE INSERT ON asset_links
WHEN (SELECT revoked_at FROM devices WHERE id = NEW.device_id) IS NOT NULL
BEGIN
    SELECT RAISE(ABORT, 'device_revoked');
END;

-- Only the columns device requests write (re-key, cloud id, the known-link upsert);
-- server-side maintenance that re-points `media_id` of old links stays possible.
CREATE TRIGGER revoked_device_no_link_update
BEFORE UPDATE OF local_id, cloud_id ON asset_links
WHEN (SELECT revoked_at FROM devices WHERE id = NEW.device_id) IS NOT NULL
BEGIN
    SELECT RAISE(ABORT, 'device_revoked');
END;

CREATE TRIGGER revoked_device_no_link_album
BEFORE INSERT ON asset_link_albums
WHEN (SELECT revoked_at FROM devices WHERE id = NEW.device_id) IS NOT NULL
BEGIN
    SELECT RAISE(ABORT, 'device_revoked');
END;

CREATE TRIGGER revoked_device_no_link_state
BEFORE INSERT ON asset_link_state
WHEN (SELECT revoked_at FROM devices WHERE id = NEW.device_id) IS NOT NULL
BEGIN
    SELECT RAISE(ABORT, 'device_revoked');
END;

CREATE TRIGGER revoked_device_no_link_state_update
BEFORE UPDATE OF local_id, favorite_set, burst_flagged, live_photo_id ON asset_link_state
WHEN (SELECT revoked_at FROM devices WHERE id = NEW.device_id) IS NOT NULL
BEGIN
    SELECT RAISE(ABORT, 'device_revoked');
END;

CREATE TRIGGER revoked_device_no_album
BEFORE INSERT ON sync_albums
WHEN (SELECT revoked_at FROM devices WHERE id = NEW.device_id) IS NOT NULL
BEGIN
    SELECT RAISE(ABORT, 'device_revoked');
END;

CREATE TRIGGER revoked_device_no_reference_face
BEFORE INSERT ON reference_faces
WHEN (SELECT revoked_at FROM devices WHERE id = NEW.device_id) IS NOT NULL
BEGIN
    SELECT RAISE(ABORT, 'device_revoked');
END;

CREATE TRIGGER revoked_device_no_reference_face_update
BEFORE UPDATE OF rel_path, sha256 ON reference_faces
WHEN (SELECT revoked_at FROM devices WHERE id = NEW.device_id) IS NOT NULL
BEGIN
    SELECT RAISE(ABORT, 'device_revoked');
END;

CREATE TRIGGER revoked_device_no_person_link
BEFORE INSERT ON person_links
WHEN NEW.device_id IS NOT NULL
 AND (SELECT revoked_at FROM devices WHERE id = NEW.device_id) IS NOT NULL
BEGIN
    SELECT RAISE(ABORT, 'device_revoked');
END;

CREATE TRIGGER revoked_device_no_cursor
BEFORE UPDATE OF sync_cursor ON devices
WHEN OLD.revoked_at IS NOT NULL
BEGIN
    SELECT RAISE(ABORT, 'device_revoked');
END;
