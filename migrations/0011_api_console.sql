ALTER TABLE ops_audit ADD COLUMN source TEXT NOT NULL DEFAULT 'external';
ALTER TABLE ops_audit ADD COLUMN request_id TEXT;
ALTER TABLE ops_audit ADD COLUMN duration_ms INTEGER;
ALTER TABLE ops_audit ADD COLUMN response_bytes INTEGER;
ALTER TABLE ops_audit ADD COLUMN operation_id TEXT;
ALTER TABLE ops_audit ADD COLUMN job_id TEXT;
ALTER TABLE ops_audit ADD COLUMN error_code TEXT;
CREATE INDEX ops_console_history ON ops_audit(principal) WHERE operation_id IS NOT NULL;
