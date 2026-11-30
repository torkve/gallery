-- Up to this version ffprobe missing on the host (or not startable) marked a video
-- `unreadable` for good. That is retried now (`FfmpegUnavailable`); the videos marked
-- `unreadable` are scanned once more (the start-up backfill enqueues them). A video
-- ffprobe rejects is marked `unreadable` again by its new scan.
UPDATE geo_media SET scanned_at = NULL, scan_result = NULL, scan_seq = scan_seq + 1
 WHERE scan_result = 'unreadable'
   AND media_id IN (SELECT id FROM media WHERE kind = 'video');
