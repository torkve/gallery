-- Namespace `faces`, version 2 (gallery-faces, phase 6).
--
-- * `face_scans`: one row per media item the face pipeline has processed, naming the
--   detector and recogniser models and the rendition (`current_file_id:developer`) it
--   used (zero faces is distinct from "not scanned").
--   The backfill enqueues `faces` jobs for photos without a row for the configured
--   models; a recogniser change alone only re-embeds.
-- * `faces.auto_confirmed`: confirmed by recognition (`auto_confirm_threshold`), not by
--   a user or an importer. Such faces never serve as recognition seeds, so one wrong
--   automatic decision cannot pull in further strangers.
-- * `faces.indexed`: 0 until the `faces-index` job (recognition + clustering) has
--   considered the face's current embedding.
-- * `face_index_dirty`: people whose confirmed faces changed since the last
--   recognition pass (all unassigned faces are re-checked against them).
-- * Boxes follow the display orientation: when an item's effective orientation
--   (`edits_json.orientation`, else `media.orientation`) changes, the trigger below
--   re-projects every face box of the item into the new frame, using the composition
--   table `face_orientation_map` (old, new → the orientation c whose box mapping
--   equals "undo old, apply new"). Landmarks are dropped (the pipeline re-derives them
--   from a detection when it needs them; embeddings do not depend on orientation).

CREATE TABLE face_scans (
    media_id   INTEGER PRIMARY KEY REFERENCES media (id) ON DELETE CASCADE,
    detector   TEXT    NOT NULL,
    recognizer TEXT    NOT NULL,
    rendition  TEXT    NOT NULL DEFAULT '',          -- ifnull(current_file_id, 0) || ':' || ifnull(developer, '')
    faces      INTEGER NOT NULL CHECK (faces >= 0),  -- detections stored by this scan
    error      TEXT,                                 -- permanent failure (undecodable file)
    scanned_at INTEGER NOT NULL
) STRICT;

CREATE INDEX face_scans_models ON face_scans (detector, recognizer);

ALTER TABLE faces ADD COLUMN auto_confirmed INTEGER NOT NULL DEFAULT 0 CHECK (auto_confirmed IN (0, 1));
ALTER TABLE faces ADD COLUMN indexed INTEGER NOT NULL DEFAULT 0 CHECK (indexed IN (0, 1));

CREATE INDEX faces_unindexed ON faces (id) WHERE indexed = 0;

CREATE TABLE face_index_dirty (
    person_id INTEGER PRIMARY KEY REFERENCES persons (id) ON DELETE CASCADE,
    gen       INTEGER NOT NULL  -- marking order; a pass removes only what it has read
) STRICT;

CREATE TABLE face_orientation_map (
    old INTEGER NOT NULL,
    new INTEGER NOT NULL,
    c   INTEGER NOT NULL,
    PRIMARY KEY (old, new)
) STRICT, WITHOUT ROWID;

INSERT INTO face_orientation_map (old, new, c) VALUES
    (1, 1, 1),
    (1, 2, 2),
    (1, 3, 3),
    (1, 4, 4),
    (1, 5, 5),
    (1, 6, 6),
    (1, 7, 7),
    (1, 8, 8),
    (2, 1, 2),
    (2, 2, 1),
    (2, 3, 4),
    (2, 4, 3),
    (2, 5, 8),
    (2, 6, 7),
    (2, 7, 6),
    (2, 8, 5),
    (3, 1, 3),
    (3, 2, 4),
    (3, 3, 1),
    (3, 4, 2),
    (3, 5, 7),
    (3, 6, 8),
    (3, 7, 5),
    (3, 8, 6),
    (4, 1, 4),
    (4, 2, 3),
    (4, 3, 2),
    (4, 4, 1),
    (4, 5, 6),
    (4, 6, 5),
    (4, 7, 8),
    (4, 8, 7),
    (5, 1, 5),
    (5, 2, 6),
    (5, 3, 7),
    (5, 4, 8),
    (5, 5, 1),
    (5, 6, 2),
    (5, 7, 3),
    (5, 8, 4),
    (6, 1, 8),
    (6, 2, 7),
    (6, 3, 6),
    (6, 4, 5),
    (6, 5, 2),
    (6, 6, 1),
    (6, 7, 4),
    (6, 8, 3),
    (7, 1, 7),
    (7, 2, 8),
    (7, 3, 5),
    (7, 4, 6),
    (7, 5, 3),
    (7, 6, 4),
    (7, 7, 1),
    (7, 8, 2),
    (8, 1, 6),
    (8, 2, 5),
    (8, 3, 8),
    (8, 4, 7),
    (8, 5, 4),
    (8, 6, 3),
    (8, 7, 2),
    (8, 8, 1);

CREATE TRIGGER media_reorient_faces
AFTER UPDATE OF orientation, edits_json ON media
WHEN coalesce(json_extract(OLD.edits_json, '$.orientation'), OLD.orientation)
     IS NOT coalesce(json_extract(NEW.edits_json, '$.orientation'), NEW.orientation)
BEGIN
    UPDATE faces SET
        box_x = max(0.0, min(1.0, CASE (SELECT c FROM face_orientation_map WHERE old = coalesce(json_extract(OLD.edits_json, '$.orientation'), OLD.orientation) AND new = coalesce(json_extract(NEW.edits_json, '$.orientation'), NEW.orientation))
            WHEN 1 THEN box_x
            WHEN 2 THEN 1.0 - box_x - box_w
            WHEN 3 THEN 1.0 - box_x - box_w
            WHEN 4 THEN box_x
            WHEN 5 THEN box_y
            WHEN 6 THEN 1.0 - box_y - box_h
            WHEN 7 THEN 1.0 - box_y - box_h
            WHEN 8 THEN box_y
            ELSE box_x END)),
        box_y = max(0.0, min(1.0, CASE (SELECT c FROM face_orientation_map WHERE old = coalesce(json_extract(OLD.edits_json, '$.orientation'), OLD.orientation) AND new = coalesce(json_extract(NEW.edits_json, '$.orientation'), NEW.orientation))
            WHEN 1 THEN box_y
            WHEN 2 THEN box_y
            WHEN 3 THEN 1.0 - box_y - box_h
            WHEN 4 THEN 1.0 - box_y - box_h
            WHEN 5 THEN box_x
            WHEN 6 THEN box_x
            WHEN 7 THEN 1.0 - box_x - box_w
            WHEN 8 THEN 1.0 - box_x - box_w
            ELSE box_y END)),
        box_w = CASE (SELECT c FROM face_orientation_map WHERE old = coalesce(json_extract(OLD.edits_json, '$.orientation'), OLD.orientation) AND new = coalesce(json_extract(NEW.edits_json, '$.orientation'), NEW.orientation))
            WHEN 1 THEN box_w
            WHEN 2 THEN box_w
            WHEN 3 THEN box_w
            WHEN 4 THEN box_w
            WHEN 5 THEN box_h
            WHEN 6 THEN box_h
            WHEN 7 THEN box_h
            WHEN 8 THEN box_h
            ELSE box_w END,
        box_h = CASE (SELECT c FROM face_orientation_map WHERE old = coalesce(json_extract(OLD.edits_json, '$.orientation'), OLD.orientation) AND new = coalesce(json_extract(NEW.edits_json, '$.orientation'), NEW.orientation))
            WHEN 1 THEN box_h
            WHEN 2 THEN box_h
            WHEN 3 THEN box_h
            WHEN 4 THEN box_h
            WHEN 5 THEN box_w
            WHEN 6 THEN box_w
            WHEN 7 THEN box_w
            WHEN 8 THEN box_w
            ELSE box_h END,
        landmarks_json = NULL
     WHERE media_id = NEW.id;
END;
