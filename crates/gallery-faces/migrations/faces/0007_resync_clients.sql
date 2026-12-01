-- A client that followed the log before this upgrade may still hold hidden items: when
-- hidden media exist (their rows were restricted by library 0004 and faces 0006), every
-- client reloads once. A restricted marker row moves the head on, and the pruned
-- boundary is set to it, so
-- `/changes` answers `reset` to every position before it (a database without hidden
-- media, a fresh one included, is left alone).
INSERT INTO change_log (entity, entity_id, op, at, vis)
SELECT 'setting', 0, 'update', CAST(strftime('%s', 'now') AS INTEGER) * 1000, 1
 WHERE EXISTS (SELECT 1 FROM media WHERE hidden = 1);
INSERT INTO settings (key, value_json, updated_at)
SELECT 'change_log.pruned_through', CAST(max(seq) AS TEXT),
       CAST(strftime('%s', 'now') AS INTEGER) * 1000
  FROM change_log
 WHERE EXISTS (SELECT 1 FROM media WHERE hidden = 1)
HAVING max(seq) IS NOT NULL
ON CONFLICT (key) DO UPDATE SET
    value_json = CAST(max(CAST(value_json AS INTEGER), CAST(excluded.value_json AS INTEGER)) AS TEXT),
    updated_at = excluded.updated_at;
