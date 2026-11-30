-- Namespace `sync` (gallery-library phone-sync package, phase 7): per-device album
-- mapping, album membership per asset link, tag attachments created by sync, per-link
-- sync state. Applied after `library` (references media, tags, events, devices).
--
-- Device scope (DESIGN.md §10): everything here is keyed by the device, so a device's
-- deltas only ever see and change its own rows. The media item of a link is always
-- derived through `asset_links` (it changes when a link is re-keyed or re-pointed).

-- One row per phone album a device has reported. `album_key` is the client's stable
-- album id when it sends one (`album_ids`), else 'name:' || name_key(name). The album
-- is resolved to a tag (album_mapping = tag) or event (album_mapping = event) once;
-- later members follow that tag/event even when the user renamed or moved it in the
-- web UI. A row whose tag_id became NULL (the user deleted the tag) is a tombstone:
-- the album is not mapped again.
CREATE TABLE sync_albums (
    device_id  INTEGER NOT NULL REFERENCES devices (id) ON DELETE CASCADE,
    album_key  TEXT    NOT NULL CHECK (album_key <> ''),
    name       TEXT    NOT NULL,
    tag_id     INTEGER REFERENCES tags (id) ON DELETE SET NULL,
    event_id   INTEGER REFERENCES events (id) ON DELETE SET NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (device_id, album_key)
) STRICT, WITHOUT ROWID;

CREATE INDEX sync_albums_tag ON sync_albums (tag_id) WHERE tag_id IS NOT NULL;
CREATE INDEX sync_albums_event ON sync_albums (event_id) WHERE event_id IS NOT NULL;

-- Album membership of a phone asset as last reported by this device's link
-- (amendment 4: `albums` is the complete set for this link). `tag_id` is the tag the
-- album resolved to (NULL in event mode).
CREATE TABLE asset_link_albums (
    device_id  INTEGER NOT NULL,
    local_id   TEXT    NOT NULL,
    album_key  TEXT    NOT NULL,
    tag_id     INTEGER REFERENCES tags (id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (device_id, local_id, album_key),
    FOREIGN KEY (device_id, album_key) REFERENCES sync_albums (device_id, album_key) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;

CREATE INDEX asset_link_albums_tag ON asset_link_albums (tag_id) WHERE tag_id IS NOT NULL;
CREATE INDEX asset_link_albums_album ON asset_link_albums (device_id, album_key);

-- "Phone sync created this tag attachment." Only claimed attachments are ever
-- detached by sync, and only when no membership of any link still resolves to the
-- same (media, tag). An attachment that existed before (web UI, Shotwell import) is
-- never claimed; a web detach removes the claim with the attachment (FK), so a later
-- web re-attach belongs to the user.
CREATE TABLE sync_tag_claims (
    media_id   INTEGER NOT NULL,
    tag_id     INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (media_id, tag_id),
    FOREIGN KEY (media_id, tag_id) REFERENCES media_tags (media_id, tag_id) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;

-- Per-link facts that are not media columns: the Live Photo pairing id (pairs
-- resources uploaded under different local ids at import time), the burst id, and
-- what this link changed itself, so that "no longer favourite / picked / in an album"
-- only undoes the link's own change, never one made by another device or the user:
-- `favorite_set` (this link raised the rating to 5 or set the flag for a favourite),
-- `burst_flagged` (this link flagged the item as its burst's picked frame) and
-- `album_event_id` (album_mapping = event: the album event this link moved it into).
CREATE TABLE asset_link_state (
    device_id      INTEGER NOT NULL REFERENCES devices (id) ON DELETE CASCADE,
    local_id       TEXT    NOT NULL,
    live_photo_id  TEXT,
    burst_id       TEXT,
    favorite_set   INTEGER NOT NULL DEFAULT 0 CHECK (favorite_set IN (0, 1)),
    burst_flagged  INTEGER NOT NULL DEFAULT 0 CHECK (burst_flagged IN (0, 1)),
    album_event_id INTEGER REFERENCES events (id) ON DELETE SET NULL,
    updated_at     INTEGER NOT NULL,
    PRIMARY KEY (device_id, local_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX asset_link_state_live ON asset_link_state (device_id, live_photo_id)
    WHERE live_photo_id IS NOT NULL;
