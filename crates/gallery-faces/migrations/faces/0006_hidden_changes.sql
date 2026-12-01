-- Change-log rows of faces on media that are hidden now were written before the log
-- recorded who may see a change (core 0003): restrict them to administrators.
UPDATE change_log SET vis = 1
 WHERE vis = 0 AND entity = 'face'
   AND entity_id IN (SELECT f.id FROM faces f JOIN media m ON m.id = f.media_id
                      WHERE m.hidden = 1);
