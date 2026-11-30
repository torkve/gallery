-- Events named automatically after their dominant place (`events.auto_name`). A row
-- means "already named once": an event the owner renamed or cleared afterwards is
-- never named again.
CREATE TABLE geo_event_names (
    event_id  INTEGER PRIMARY KEY REFERENCES events (id) ON DELETE CASCADE,
    place_id  INTEGER REFERENCES places (id) ON DELETE SET NULL,
    named_at  INTEGER NOT NULL
) STRICT;
