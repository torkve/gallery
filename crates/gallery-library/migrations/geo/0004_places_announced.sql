-- Places existing before `places.announced` (library 0005) count as announced only
-- where that is demonstrable: a change-log insert of the place that callers who do not
-- see hidden media can read (vis 0 = public, 3 = became visible), or the place is
-- listed now (a visible, non-trashed item is at it or below it, as `GET /places`
-- counts). A place known only from hidden media stays unannounced: it is announced
-- when it gets its first visible item.
UPDATE places SET announced = 1
 WHERE announced = 0
   AND (EXISTS (SELECT 1 FROM change_log c
                 WHERE c.entity = 'place' AND c.entity_id = places.id
                   AND c.op = 'insert' AND c.vis IN (0, 3))
        OR EXISTS (SELECT 1 FROM media m LEFT JOIN geo_places g ON g.place_id = m.place_id
                    WHERE m.hidden = 0 AND m.trashed_at IS NULL
                      AND (m.place_id = places.id OR g.admin1_id = places.id
                           OR g.country_id = places.id)));
