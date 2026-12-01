-- Who may see a change (docs/SECURITY.md "Roles", hidden media): 0 = everybody;
-- 1 = restricted, the change concerns only hidden media (administrators only);
-- 2 = the entity became hidden (a `delete` for everybody else); 3 = the entity became
-- visible (an `insert` for everybody else). Older rows are 0 (the library and faces
-- namespaces restrict those of media and faces that are hidden).
ALTER TABLE change_log ADD COLUMN vis INTEGER NOT NULL DEFAULT 0 CHECK (vis IN (0, 1, 2, 3));
