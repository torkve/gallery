-- Namespace `library` (gallery-library): roots, media, files, events, tags, rolls,
-- saved searches, places, uploads, phone asset links, Shotwell import map.
-- References auth.users / auth.devices (namespace `auth` is applied first).

-- Library roots. Paths of media are stored relative to a root, so a root can move.
CREATE TABLE roots (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    path       TEXT    NOT NULL UNIQUE CHECK (substr(path, 1, 1) = '/'),
    kind       TEXT    NOT NULL CHECK (kind IN ('library', 'trash', 'companion')),
    created_at INTEGER NOT NULL
) STRICT;

CREATE TABLE import_rolls (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    started_at  INTEGER NOT NULL,
    source      TEXT    NOT NULL CHECK (source IN ('shotwell', 'web', 'device', 'cli', 'reconcile')),
    user_id     INTEGER REFERENCES users (id) ON DELETE SET NULL,
    device_id   INTEGER REFERENCES devices (id) ON DELETE SET NULL,
    shotwell_id INTEGER                              -- Shotwell import_id
) STRICT;

CREATE INDEX import_rolls_started ON import_rolls (started_at, id);

-- Reverse-geocoded localities (GeoNames cities15000).
CREATE TABLE places (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    geoname_id INTEGER NOT NULL UNIQUE,
    name       TEXT    NOT NULL,
    admin1     TEXT,
    country    TEXT    NOT NULL CHECK (length(country) = 2),
    lat        REAL    NOT NULL CHECK (lat BETWEEN -90 AND 90),
    lon        REAL    NOT NULL CHECK (lon BETWEEN -180 AND 180)
) STRICT;

CREATE TABLE events (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    name             TEXT,                           -- NULL = unnamed
    comment          TEXT,
    primary_media_id INTEGER REFERENCES media (id) ON DELETE SET NULL,
    auto             INTEGER NOT NULL DEFAULT 0 CHECK (auto IN (0, 1)),
    day_key          TEXT,                           -- YYYY-MM-DD event day (04:00 boundary) of auto events
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL,
    shotwell_id      INTEGER,
    CHECK (auto = 0 OR day_key IS NOT NULL)
) STRICT;

CREATE INDEX events_day ON events (day_key) WHERE auto = 1;

-- One row per photo or video. The row describes the master file; other files of the
-- item are in media_files. A (root_id, rel_path) is never shared between a media row
-- and a media_files row (enforced by the writer).
CREATE TABLE media (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    kind             TEXT    NOT NULL CHECK (kind IN ('photo', 'video')),
    root_id          INTEGER NOT NULL REFERENCES roots (id),
    rel_path         TEXT    NOT NULL CHECK (rel_path <> '' AND substr(rel_path, 1, 1) <> '/'),
    file_name        TEXT    NOT NULL,
    size             INTEGER NOT NULL CHECK (size >= 0),
    md5              BLOB CHECK (md5 IS NULL OR length(md5) = 16),        -- legacy, Shotwell matching
    sha256           BLOB CHECK (sha256 IS NULL OR length(sha256) = 32),  -- content hash; filled by a job for imports
    format           TEXT    NOT NULL,               -- gallery_types::MediaFormat
    width            INTEGER CHECK (width IS NULL OR width > 0),          -- stored (unrotated) pixels
    height           INTEGER CHECK (height IS NULL OR height > 0),
    orientation      INTEGER NOT NULL DEFAULT 1 CHECK (orientation BETWEEN 1 AND 8), -- master's EXIF orientation
    duration_ms      INTEGER CHECK (duration_ms IS NULL OR duration_ms >= 0),
    taken_utc        INTEGER,                        -- capture instant (unix ms)
    taken_offset_min INTEGER CHECK (taken_offset_min IS NULL OR taken_offset_min BETWEEN -1080 AND 1080),
    taken_local      TEXT,                           -- naive wall-clock YYYY-MM-DDTHH:MM:SS
    file_mtime       INTEGER,
    imported_at      INTEGER NOT NULL,
    import_roll_id   INTEGER REFERENCES import_rolls (id) ON DELETE SET NULL,
    event_id         INTEGER REFERENCES events (id) ON DELETE SET NULL,
    title            TEXT,
    comment          TEXT,
    rating           INTEGER NOT NULL DEFAULT 0 CHECK (rating BETWEEN -1 AND 5),
    flagged          INTEGER NOT NULL DEFAULT 0 CHECK (flagged IN (0, 1)),
    hidden           INTEGER NOT NULL DEFAULT 0 CHECK (hidden IN (0, 1)),
    trashed_at       INTEGER,                        -- NULL = not in trash
    offline          INTEGER NOT NULL DEFAULT 0 CHECK (offline IN (0, 1)),
    edits_json       TEXT CHECK (edits_json IS NULL OR json_valid(edits_json)), -- gallery_types::Edits
    edits_rev        INTEGER NOT NULL DEFAULT 0 CHECK (edits_rev >= 0),         -- keys the derivative cache
    developer        TEXT CHECK (developer IN ('shotwell', 'camera', 'embedded')),
    current_file_id  INTEGER REFERENCES media_files (id) ON DELETE SET NULL,    -- NULL = master
    camera_make      TEXT,
    camera_model     TEXT,
    lens             TEXT,
    iso              INTEGER CHECK (iso IS NULL OR iso > 0),
    aperture         REAL,                           -- f-number
    shutter_s        REAL,                           -- exposure time, seconds
    focal_mm         REAL,
    lat              REAL CHECK (lat IS NULL OR lat BETWEEN -90 AND 90),
    lon              REAL CHECK (lon IS NULL OR lon BETWEEN -180 AND 180),
    alt              REAL,
    location_source  TEXT CHECK (location_source IN ('exif', 'device', 'manual')),
    place_id         INTEGER REFERENCES places (id) ON DELETE SET NULL,
    burst_id         TEXT,                           -- groups the frames of a phone burst
    shotwell_kind    TEXT CHECK (shotwell_kind IN ('photo', 'video')),
    shotwell_id      INTEGER,
    UNIQUE (root_id, rel_path),
    CHECK ((lat IS NULL) = (lon IS NULL)),
    CHECK ((lat IS NULL) = (location_source IS NULL)),
    CHECK (alt IS NULL OR lat IS NOT NULL),
    CHECK ((taken_utc IS NULL) = (taken_local IS NULL)),
    CHECK (taken_offset_min IS NULL OR taken_utc IS NOT NULL),
    CHECK ((shotwell_kind IS NULL) = (shotwell_id IS NULL)),
    CHECK (kind = 'video' OR duration_ms IS NULL)
) STRICT;

CREATE INDEX media_taken ON media (taken_utc, id);                -- keyset pagination
CREATE INDEX media_imported ON media (imported_at, id);
CREATE INDEX media_event ON media (event_id, taken_utc, id) WHERE event_id IS NOT NULL;
CREATE INDEX media_roll ON media (import_roll_id) WHERE import_roll_id IS NOT NULL;
CREATE INDEX media_sha256 ON media (sha256) WHERE sha256 IS NOT NULL;
CREATE INDEX media_md5 ON media (md5) WHERE md5 IS NOT NULL;
CREATE INDEX media_trashed ON media (trashed_at) WHERE trashed_at IS NOT NULL;
CREATE INDEX media_flagged ON media (taken_utc, id) WHERE flagged = 1;
CREATE INDEX media_place ON media (place_id) WHERE place_id IS NOT NULL;
CREATE INDEX media_burst ON media (burst_id) WHERE burst_id IS NOT NULL;
CREATE UNIQUE INDEX media_shotwell ON media (shotwell_kind, shotwell_id) WHERE shotwell_id IS NOT NULL;

-- Files of a media item other than its master: RAW developments, edited versions,
-- Live Photo movies, originals, sidecars.
CREATE TABLE media_files (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    media_id   INTEGER NOT NULL REFERENCES media (id) ON DELETE CASCADE,
    role       TEXT    NOT NULL CHECK (role IN ('raw_development', 'edited', 'live_movie', 'original', 'sidecar')),
    root_id    INTEGER NOT NULL REFERENCES roots (id),
    rel_path   TEXT    NOT NULL CHECK (rel_path <> '' AND substr(rel_path, 1, 1) <> '/'),
    size       INTEGER NOT NULL CHECK (size >= 0),
    md5        BLOB CHECK (md5 IS NULL OR length(md5) = 16),
    sha256     BLOB CHECK (sha256 IS NULL OR length(sha256) = 32),
    format     TEXT    NOT NULL,
    width      INTEGER CHECK (width IS NULL OR width > 0),
    height     INTEGER CHECK (height IS NULL OR height > 0),
    developer  TEXT CHECK (developer IN ('shotwell', 'camera', 'embedded')),
    offline    INTEGER NOT NULL DEFAULT 0 CHECK (offline IN (0, 1)),
    created_at INTEGER NOT NULL,
    shotwell_id INTEGER,                             -- BackingPhotoTable id
    UNIQUE (root_id, rel_path),
    CHECK ((role = 'raw_development') = (developer IS NOT NULL))
) STRICT;

CREATE INDEX media_files_media ON media_files (media_id, role);
CREATE INDEX media_files_sha256 ON media_files (sha256) WHERE sha256 IS NOT NULL;
CREATE INDEX media_files_md5 ON media_files (md5) WHERE md5 IS NOT NULL;

-- R*Tree over media locations, maintained by triggers (id = media.id).
CREATE VIRTUAL TABLE media_geo_rtree USING rtree (id, min_lat, max_lat, min_lon, max_lon);

CREATE TRIGGER media_geo_insert AFTER INSERT ON media
WHEN NEW.lat IS NOT NULL
BEGIN
    INSERT INTO media_geo_rtree (id, min_lat, max_lat, min_lon, max_lon)
    VALUES (NEW.id, NEW.lat, NEW.lat, NEW.lon, NEW.lon);
END;

CREATE TRIGGER media_geo_update AFTER UPDATE OF lat, lon ON media
BEGIN
    DELETE FROM media_geo_rtree WHERE id = OLD.id;
    INSERT INTO media_geo_rtree (id, min_lat, max_lat, min_lon, max_lon)
    SELECT NEW.id, NEW.lat, NEW.lat, NEW.lon, NEW.lon WHERE NEW.lat IS NOT NULL;
END;

CREATE TRIGGER media_geo_delete AFTER DELETE ON media
BEGIN
    DELETE FROM media_geo_rtree WHERE id = OLD.id;
END;

-- Tag tree. Uniqueness is per parent on name_key (NFC + Unicode lowercase, computed in
-- Rust); root tags (parent_id NULL) are made unique through ifnull(parent_id, 0).
CREATE TABLE tags (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    parent_id   INTEGER REFERENCES tags (id) ON DELETE CASCADE,
    name        TEXT    NOT NULL CHECK (name <> '' AND instr(name, '/') = 0),
    name_key    TEXT    NOT NULL CHECK (name_key <> ''),
    created_at  INTEGER NOT NULL,
    shotwell_id INTEGER,
    CHECK (parent_id IS NULL OR parent_id <> id)
) STRICT;

CREATE UNIQUE INDEX tags_parent_name ON tags (ifnull(parent_id, 0), name_key);
CREATE INDEX tags_parent ON tags (parent_id);

-- Explicit attachments only; ancestors are implied through the tree.
CREATE TABLE media_tags (
    media_id INTEGER NOT NULL REFERENCES media (id) ON DELETE CASCADE,
    tag_id   INTEGER NOT NULL REFERENCES tags (id) ON DELETE CASCADE,
    PRIMARY KEY (media_id, tag_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX media_tags_tag ON media_tags (tag_id, media_id);

-- Content that must not be re-imported (user removals, Shotwell tombstones).
CREATE TABLE ignored_hashes (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    sha256     BLOB CHECK (sha256 IS NULL OR length(sha256) = 32),
    md5        BLOB CHECK (md5 IS NULL OR length(md5) = 16),
    path       TEXT,                                 -- last known location, informational
    reason     TEXT    NOT NULL CHECK (reason IN ('removed', 'shotwell_tombstone')),
    created_at INTEGER NOT NULL,
    CHECK (sha256 IS NOT NULL OR md5 IS NOT NULL)
) STRICT;

CREATE INDEX ignored_hashes_sha256 ON ignored_hashes (sha256) WHERE sha256 IS NOT NULL;
CREATE INDEX ignored_hashes_md5 ON ignored_hashes (md5) WHERE md5 IS NOT NULL;

-- Saved searches: query_json is a gallery_types::SearchQuery AST.
CREATE TABLE saved_searches (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    name        TEXT    NOT NULL CHECK (name <> ''),
    name_key    TEXT    NOT NULL UNIQUE,
    query_json  TEXT    NOT NULL CHECK (json_valid(query_json)),
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL,
    shotwell_id INTEGER
) STRICT;

-- Resumable uploads. The bytes live in the staging directory under staging_name.
CREATE TABLE uploads (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id          INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    device_id        INTEGER REFERENCES devices (id) ON DELETE CASCADE,
    sha256           BLOB    NOT NULL CHECK (length(sha256) = 32),
    size             INTEGER NOT NULL CHECK (size >= 0),
    received         INTEGER NOT NULL DEFAULT 0 CHECK (received BETWEEN 0 AND size),
    state            TEXT    NOT NULL DEFAULT 'receiving'
                             CHECK (state IN ('receiving', 'received', 'imported', 'duplicate', 'failed', 'expired')),
    file_name        TEXT    NOT NULL CHECK (file_name <> ''),
    mtime            INTEGER,
    client_meta_json TEXT    NOT NULL DEFAULT '{}' CHECK (json_valid(client_meta_json)),
    token_hash       BLOB UNIQUE CHECK (token_hash IS NULL OR length(token_hash) = 32),
    expires_at       INTEGER NOT NULL,
    staging_name     TEXT    NOT NULL UNIQUE,
    media_id         INTEGER REFERENCES media (id) ON DELETE SET NULL, -- NULL after a purge
    error            TEXT,
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL,
    CHECK (state <> 'received' OR received = size)
) STRICT;

CREATE INDEX uploads_sha256 ON uploads (sha256, size);
CREATE INDEX uploads_open ON uploads (expires_at) WHERE state IN ('receiving', 'received');
CREATE INDEX uploads_device ON uploads (device_id) WHERE device_id IS NOT NULL;

-- Phone asset ↔ media mapping, per device and resource variant
-- (variant values: gallery_types::ResourceRole).
CREATE TABLE asset_links (
    device_id  INTEGER NOT NULL REFERENCES devices (id) ON DELETE CASCADE,
    local_id   TEXT    NOT NULL,
    variant    TEXT    NOT NULL CHECK (variant IN ('original', 'edited', 'live_movie', 'alternate')),
    cloud_id   TEXT,
    media_id   INTEGER NOT NULL REFERENCES media (id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (device_id, local_id, variant)
) STRICT, WITHOUT ROWID;

CREATE INDEX asset_links_media ON asset_links (media_id);
CREATE INDEX asset_links_cloud ON asset_links (device_id, cloud_id) WHERE cloud_id IS NOT NULL;

-- Re-runnable Shotwell import. One row per imported Shotwell row; shotwell_key (file
-- name, time_created, …) distinguishes a reused Shotwell id from the original row.
-- imported_fingerprint is a JSON object of the field values as last imported (for
-- three-way updates: a field is updated only while the server value still equals it).
CREATE TABLE shotwell_map (
    source_table         TEXT    NOT NULL CHECK (source_table IN (
                             'PhotoTable', 'VideoTable', 'BackingPhotoTable', 'EventTable',
                             'TagTable', 'FaceTable', 'FaceLocationTable', 'SavedSearchDBTable',
                             'TombstoneTable')),
    shotwell_id          INTEGER NOT NULL,
    shotwell_key         TEXT    NOT NULL,
    entity_id            INTEGER NOT NULL,           -- id in the target table for source_table
    imported_fingerprint TEXT    NOT NULL CHECK (json_valid(imported_fingerprint)),
    first_imported_at    INTEGER NOT NULL,
    last_imported_at     INTEGER NOT NULL,
    PRIMARY KEY (source_table, shotwell_id, shotwell_key)
) STRICT, WITHOUT ROWID;

CREATE INDEX shotwell_map_entity ON shotwell_map (source_table, entity_id);
