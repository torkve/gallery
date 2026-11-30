-- Namespace `faces` (gallery-faces): people, faces, embeddings, rejections, links.
-- References library.media and auth.devices (applied earlier).

CREATE TABLE persons (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    name          TEXT    NOT NULL CHECK (name <> ''),
    name_key      TEXT    NOT NULL,                  -- gallery_types::tags::name_key(name); not unique
    cover_face_id INTEGER REFERENCES faces (id) ON DELETE SET NULL,
    hidden        INTEGER NOT NULL DEFAULT 0 CHECK (hidden IN (0, 1)),
    created_at    INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL,
    shotwell_id   INTEGER
) STRICT;

CREATE INDEX persons_name ON persons (name_key, id);

-- Face boxes are normalised (0..1) to the oriented, uncropped original.
CREATE TABLE faces (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    media_id       INTEGER NOT NULL REFERENCES media (id) ON DELETE CASCADE,
    box_x          REAL    NOT NULL CHECK (box_x >= 0 AND box_x <= 1),
    box_y          REAL    NOT NULL CHECK (box_y >= 0 AND box_y <= 1),
    box_w          REAL    NOT NULL CHECK (box_w > 0 AND box_w <= 1),
    box_h          REAL    NOT NULL CHECK (box_h > 0 AND box_h <= 1),
    landmarks_json TEXT CHECK (landmarks_json IS NULL OR json_valid(landmarks_json)),
    quality        REAL CHECK (quality IS NULL OR quality BETWEEN 0 AND 1),
    detector_model TEXT,                             -- model that produced the box
    person_id      INTEGER REFERENCES persons (id) ON DELETE SET NULL,
    state          TEXT    NOT NULL CHECK (state IN ('detected', 'suggested', 'confirmed', 'rejected', 'manual')),
    source         TEXT    NOT NULL CHECK (source IN ('detector', 'manual', 'shotwell', 'apple')),
    score          REAL CHECK (score IS NULL OR score BETWEEN 0 AND 1), -- suggestion similarity
    cluster_id     INTEGER CHECK (cluster_id IS NULL OR cluster_id > 0), -- unnamed-cluster label (≥ 1)
    created_at     INTEGER NOT NULL,
    updated_at     INTEGER NOT NULL,
    shotwell_id    INTEGER,                          -- FaceLocationTable id
    CHECK (state NOT IN ('suggested', 'confirmed') OR person_id IS NOT NULL),
    CHECK (state <> 'detected' OR person_id IS NULL)
) STRICT;

-- Deleting a person turns its suggested/confirmed faces back into unassigned
-- detections (runs before the ON DELETE SET NULL action, which would otherwise
-- violate the state CHECK above). Manual and rejected faces just lose the person.
CREATE TRIGGER persons_delete_unassign BEFORE DELETE ON persons
BEGIN
    UPDATE faces SET state = 'detected', person_id = NULL, score = NULL, updated_at = updated_at
     WHERE person_id = OLD.id AND state IN ('suggested', 'confirmed');
END;

CREATE INDEX faces_media ON faces (media_id);
CREATE INDEX faces_person ON faces (person_id, state) WHERE person_id IS NOT NULL;
CREATE INDEX faces_cluster ON faces (cluster_id) WHERE cluster_id IS NOT NULL;
CREATE INDEX faces_state ON faces (state, id);

-- One embedding per face and model; changing the model re-embeds.
CREATE TABLE face_embeddings (
    face_id    INTEGER NOT NULL REFERENCES faces (id) ON DELETE CASCADE,
    model_id   TEXT    NOT NULL,
    dim        INTEGER NOT NULL CHECK (dim > 0),
    vec        BLOB    NOT NULL CHECK (length(vec) = dim * 4), -- little-endian f32 × dim
    created_at INTEGER NOT NULL,
    PRIMARY KEY (face_id, model_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX face_embeddings_model ON face_embeddings (model_id);

-- "This face is not that person" (remembered rejections of suggestions).
CREATE TABLE face_rejections (
    face_id    INTEGER NOT NULL REFERENCES faces (id) ON DELETE CASCADE,
    person_id  INTEGER NOT NULL REFERENCES persons (id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (face_id, person_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX face_rejections_person ON face_rejections (person_id);

-- External identities of a person: contact, album, Apple Photos person.
CREATE TABLE person_links (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    person_id   INTEGER NOT NULL REFERENCES persons (id) ON DELETE CASCADE,
    source      TEXT    NOT NULL CHECK (source IN ('contact', 'album', 'apple')),
    external_id TEXT    NOT NULL CHECK (external_id <> ''),
    device_id   INTEGER REFERENCES devices (id) ON DELETE CASCADE,
    label       TEXT,
    created_at  INTEGER NOT NULL,
    CHECK (source = 'apple' OR device_id IS NOT NULL)
) STRICT;

CREATE UNIQUE INDEX person_links_identity ON person_links (source, external_id, ifnull(device_id, 0));
CREATE INDEX person_links_person ON person_links (person_id);
