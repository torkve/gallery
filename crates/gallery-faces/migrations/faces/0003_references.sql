-- Namespace `faces`, version 3 (gallery-faces, final integration wave).
--
-- * `faces.dismissed_cluster`: the cluster label a user dismissed this face under
--   (`POST /faces/clusters/{id}/dismiss`). A dismissed face stays an unassigned
--   detection (recognition may still suggest a person for it) but clustering leaves it
--   out. Labels are never reused (monotonic counter), so the label also identifies the
--   dismissal for the undo (`POST /faces/clusters/{id}/restore`). A rescan that
--   updates the row in place (same face, IoU ≥ 0.5) keeps the mark; a new detection
--   row does not have it. A user assigning the face clears it.
-- * `person_references`: person-level reference embeddings (a contact photo uploaded
--   by a phone for the person). They are recognition seeds that can produce
--   suggestions but never auto-confirm on their own. Keyed by
--   (source, external_id, device): the same contact on the same device has one
--   reference. `model_id` names the recogniser of `vec`; references of another model
--   are ignored until their owner re-embeds them from its stored image.

ALTER TABLE faces ADD COLUMN dismissed_cluster INTEGER
    CHECK (dismissed_cluster IS NULL OR dismissed_cluster > 0);

CREATE INDEX faces_dismissed ON faces (dismissed_cluster) WHERE dismissed_cluster IS NOT NULL;

CREATE TABLE person_references (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    person_id   INTEGER NOT NULL REFERENCES persons (id) ON DELETE CASCADE,
    source      TEXT    NOT NULL CHECK (source IN ('contact')),
    external_id TEXT    NOT NULL CHECK (external_id <> ''),
    device_id   INTEGER REFERENCES devices (id) ON DELETE CASCADE,  -- owner device
    model_id    TEXT    NOT NULL CHECK (model_id <> ''),
    dim         INTEGER NOT NULL CHECK (dim > 0),
    vec         BLOB    NOT NULL CHECK (length(vec) = dim * 4),      -- little-endian f32 × dim
    quality     REAL    CHECK (quality IS NULL OR quality BETWEEN 0 AND 1),
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
) STRICT;

CREATE UNIQUE INDEX person_references_identity
    ON person_references (source, external_id, ifnull(device_id, 0));
CREATE INDEX person_references_person ON person_references (person_id);
CREATE INDEX person_references_device ON person_references (device_id) WHERE device_id IS NOT NULL;
