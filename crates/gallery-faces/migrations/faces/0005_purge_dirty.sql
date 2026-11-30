-- Namespace `faces`, version 5.
--
-- Deleting a seed face (confirmed or manual with a person, not auto-confirmed) —
-- directly, or cascaded from its media row by a purge or a removal — marks its person
-- dirty: the next `faces-index` pass re-checks the suggestions that may have rested on
-- it (the library's delete hook schedules that pass). Trashing does not change the
-- seeds (a seed counts while its media is in the trash), so only deletion needs this.

CREATE TRIGGER faces_delete_dirty
AFTER DELETE ON faces
WHEN OLD.person_id IS NOT NULL AND OLD.state IN ('confirmed', 'manual') AND OLD.auto_confirmed = 0
BEGIN
    INSERT INTO face_index_dirty (person_id, gen)
    SELECT OLD.person_id, (SELECT ifnull(max(gen), 0) + 1 FROM face_index_dirty)
     WHERE EXISTS (SELECT 1 FROM persons WHERE id = OLD.person_id)
    ON CONFLICT (person_id) DO UPDATE SET gen = excluded.gen;
END;
