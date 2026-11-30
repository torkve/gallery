-- Namespace `phone_people` (gallery-server phone-sync glue, phase 7): reference faces
-- uploaded by phones for the Contacts link (DESIGN.md §11.3 "People"). Applied after
-- `faces` (references persons) and `auth` (devices).
--
-- A reference face is not a library face: it has no media item (faces.media_id is
-- NOT NULL), so it lives here with its own embedding. The image is a companion file
-- (`root_id` of kind 'companion', `rel_path` below it). Keyed by (device, source,
-- external_id): uploading again replaces the image and its embedding.
CREATE TABLE reference_faces (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    device_id   INTEGER NOT NULL REFERENCES devices (id) ON DELETE CASCADE,
    source      TEXT    NOT NULL CHECK (source = 'contact'),
    external_id TEXT    NOT NULL CHECK (external_id <> ''),
    person_id   INTEGER NOT NULL REFERENCES persons (id) ON DELETE CASCADE,
    root_id     INTEGER NOT NULL REFERENCES roots (id),
    rel_path    TEXT    NOT NULL CHECK (rel_path <> '' AND substr(rel_path, 1, 1) <> '/'),
    sha256      BLOB    NOT NULL CHECK (length(sha256) = 32),
    size        INTEGER NOT NULL CHECK (size >= 0),
    state       TEXT    NOT NULL DEFAULT 'pending'
                        CHECK (state IN ('pending', 'embedded', 'no_face', 'failed')),
    model_id    TEXT,                                -- recogniser of `vec`
    dim         INTEGER CHECK (dim IS NULL OR dim > 0),
    vec         BLOB CHECK (vec IS NULL OR length(vec) = dim * 4), -- little-endian f32 × dim
    quality     REAL CHECK (quality IS NULL OR quality BETWEEN 0 AND 1),
    error       TEXT,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL,
    UNIQUE (device_id, source, external_id),
    CHECK ((state = 'embedded') = (vec IS NOT NULL))
) STRICT;

CREATE INDEX reference_faces_person ON reference_faces (person_id);
CREATE INDEX reference_faces_state ON reference_faces (state) WHERE state = 'pending';
