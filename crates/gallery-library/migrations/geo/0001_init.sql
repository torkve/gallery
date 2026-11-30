-- Namespace `geo` (gallery-library geo package, phase 5): GPS scan state and place
-- hierarchy. Applied after `library`.

-- Per-media geolocation state.
--  * scanned_at: when the master file's metadata was read for a position (or the
--    position was decided otherwise, e.g. a manual clear); NULL = never. Media without
--    GPS are scanned once, not on every backfill.
--  * geocoded_lat/lon: the coordinates media.place_id was computed from (NULL = not
--    geocoded). A row whose media.lat/lon differ is re-geocoded by the backfill, so
--    writers that change a location without going through the geo code still end up
--    with the right place.
--  * scan_seq: advanced by every decision and rescan request; a scan that read the
--    file under an older value is discarded.
--  * dataset: version of the embedded GeoNames snapshot used.
CREATE TABLE geo_media (
    media_id     INTEGER PRIMARY KEY REFERENCES media (id) ON DELETE CASCADE,
    scanned_at   INTEGER,
    scan_result  TEXT CHECK (scan_result IN ('gps', 'none', 'unreadable', 'decided')),
    scan_seq     INTEGER NOT NULL DEFAULT 0,  -- advanced by every decision and rescan request
    geocoded_lat REAL,
    geocoded_lon REAL,
    dataset      INTEGER,
    updated_at   INTEGER NOT NULL,
    CHECK ((scanned_at IS NULL) = (scan_result IS NULL)),
    CHECK ((geocoded_lat IS NULL) = (geocoded_lon IS NULL))
) STRICT;

-- Hierarchy over `places`: country → first-level division → locality. A media item
-- is attached to its locality (or to its country when no locality is near); the place
-- filter of /media matches a place and everything beneath it.
CREATE TABLE geo_places (
    place_id   INTEGER PRIMARY KEY REFERENCES places (id) ON DELETE CASCADE,
    level      TEXT    NOT NULL CHECK (level IN ('country', 'admin1', 'city')),
    country_id INTEGER REFERENCES places (id) ON DELETE CASCADE,   -- NULL for countries
    admin1_id  INTEGER REFERENCES places (id) ON DELETE SET NULL,  -- cities only
    name_ru    TEXT,                                               -- Russian name (text search)
    CHECK ((level = 'country') = (country_id IS NULL)),
    CHECK (level = 'city' OR admin1_id IS NULL)
) STRICT;

CREATE INDEX geo_places_country ON geo_places (country_id) WHERE country_id IS NOT NULL;
CREATE INDEX geo_places_admin1 ON geo_places (admin1_id) WHERE admin1_id IS NOT NULL;
