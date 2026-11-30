-- Earliest run_after of queued jobs per kind (the job engine's next wake-up time).
CREATE INDEX jobs_due ON jobs (kind, run_after) WHERE state = 'queued';
