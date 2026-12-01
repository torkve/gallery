-- Namespace `library`, version 3.
--
-- Partial index for the "missing files" view (`offline=true`, `{"op":"offline"}`),
-- mirroring `media_flagged`: few rows are offline, so the index stays small and the
-- listing is a range scan in `(taken_utc, id)` order.
CREATE INDEX media_offline ON media (taken_utc, id) WHERE offline = 1;
