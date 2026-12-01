-- Change-log rows of media that are hidden now were written before the log recorded
-- who may see a change (core 0003): restrict them to administrators.
UPDATE change_log SET vis = 1
 WHERE vis = 0 AND entity = 'media'
   AND entity_id IN (SELECT id FROM media WHERE hidden = 1);
