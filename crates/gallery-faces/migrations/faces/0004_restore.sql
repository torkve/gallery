-- Namespace `faces`, version 4.
--
-- * Apple links (a Photos person UUID) are library-wide: the Apple import resolves
--   them without a device, so a link with a `device_id` is refused (new rows; the
--   API never wrote one).
-- * Recognition passes skip faces of media in the trash, so a decision that changed
--   meanwhile (a seed or reference withdrawn, a dirty person re-evaluated) never
--   reached them. Restoring an item from the trash marks its faces unindexed: the next
--   `faces-index` pass re-evaluates them against all current seeds, as new faces.

CREATE TRIGGER media_restore_faces
AFTER UPDATE OF trashed_at ON media
WHEN OLD.trashed_at IS NOT NULL AND NEW.trashed_at IS NULL
BEGIN
    UPDATE faces SET indexed = 0 WHERE media_id = NEW.id AND indexed = 1;
END;

CREATE TRIGGER person_links_apple_no_device_insert
BEFORE INSERT ON person_links
WHEN NEW.source = 'apple' AND NEW.device_id IS NOT NULL
BEGIN
    SELECT RAISE(ABORT, 'apple links have no device');
END;

CREATE TRIGGER person_links_apple_no_device_update
BEFORE UPDATE OF source, device_id ON person_links
WHEN NEW.source = 'apple' AND NEW.device_id IS NOT NULL
BEGIN
    SELECT RAISE(ABORT, 'apple links have no device');
END;
