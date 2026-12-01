-- Whether a place was announced to everybody in the change log (a public `insert`):
-- once, when it first gets a visible item. Which existing places count as announced is
-- decided by the geo namespace (geo 0004), which knows the place hierarchy.
ALTER TABLE places ADD COLUMN announced INTEGER NOT NULL DEFAULT 0 CHECK (announced IN (0, 1));

-- Whether `hidden` was set by an administrator (or the Shotwell import): such an item
-- is out of reach of the devices of users who are not administrators, even the one
-- that uploaded it. An item a non-admin's own phone hid is not locked. Items hidden at
-- this upgrade count as locked.
ALTER TABLE media ADD COLUMN hidden_locked INTEGER NOT NULL DEFAULT 0
    CHECK (hidden_locked IN (0, 1));
UPDATE media SET hidden_locked = 1 WHERE hidden = 1;
