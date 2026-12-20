-- Preserve all existing verdicts and keep the primary matrix on the user's templates.
ALTER TABLE cell_results ADD COLUMN cli_mode TEXT NOT NULL DEFAULT 'default';
ALTER TABLE cell_results ADD COLUMN reconcile_attempts INTEGER NOT NULL DEFAULT 0;
ALTER TABLE cell_results ADD COLUMN reconcile_after_ms INTEGER NOT NULL DEFAULT 0;
ALTER TABLE cell_results ADD COLUMN judgement_version INTEGER NOT NULL DEFAULT 1;
ALTER TABLE scenario_results ADD COLUMN process_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE scenario_results ADD COLUMN terminal_request_id TEXT NOT NULL DEFAULT '';
ALTER TABLE scenario_results ADD COLUMN warning_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE scenario_results ADD COLUMN metadata_warning_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE scenario_results ADD COLUMN router_http_status INTEGER;
ALTER TABLE scenario_results ADD COLUMN finished_at INTEGER;
CREATE TABLE zen_share_bindings (
  environment_id INTEGER NOT NULL REFERENCES environments(id) ON DELETE CASCADE,
  share_id TEXT NOT NULL,
  app TEXT NOT NULL,
  provider_id TEXT NOT NULL,
  base_url TEXT NOT NULL,
  PRIMARY KEY(environment_id, share_id, app)
);
