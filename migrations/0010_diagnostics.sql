ALTER TABLE runs ADD COLUMN purpose TEXT NOT NULL DEFAULT 'matrix';
ALTER TABLE cell_results ADD COLUMN purpose TEXT NOT NULL DEFAULT 'matrix';
DROP VIEW recent_conclusions;
DROP VIEW latest_display;
DROP VIEW current_results;
CREATE VIEW bound_results AS
 SELECT c.* FROM cell_results c JOIN execution_contexts x
 ON c.environment_id=x.environment_id AND c.provider_id=x.provider_id AND c.agent_id=x.agent_id AND c.execution_context=x.context;
CREATE VIEW current_results AS SELECT * FROM bound_results WHERE purpose='matrix';

CREATE TABLE ops_secret (salt BLOB NOT NULL);
INSERT INTO ops_secret VALUES(randomblob(32));
CREATE TABLE ops_jobs (
 id TEXT PRIMARY KEY, principal TEXT NOT NULL, token_hash TEXT NOT NULL,
 idem TEXT NOT NULL, request TEXT NOT NULL, source TEXT REFERENCES ops_jobs,
 state TEXT NOT NULL, reason TEXT NOT NULL DEFAULT '', run_id INTEGER UNIQUE REFERENCES runs ON DELETE SET NULL,
 snapshot TEXT, reserved INTEGER NOT NULL, created INTEGER NOT NULL, updated INTEGER NOT NULL,
 version INTEGER NOT NULL DEFAULT 1, UNIQUE(principal,idem)
);
CREATE TABLE ops_audit(at INTEGER NOT NULL, principal TEXT NOT NULL, operation TEXT NOT NULL, object TEXT, status INTEGER);
CREATE INDEX ops_rate ON ops_audit(principal,at);
CREATE TABLE ops_attempts (
 id TEXT PRIMARY KEY, scenario_id INTEGER NOT NULL REFERENCES scenario_results ON DELETE CASCADE,
 started INTEGER NOT NULL, finished INTEGER, verdict TEXT, reason TEXT, continuation TEXT
);
CREATE INDEX ops_scenario ON ops_attempts(scenario_id);
CREATE TABLE ops_turns (
 id TEXT PRIMARY KEY, attempt TEXT NOT NULL REFERENCES ops_attempts ON DELETE CASCADE,
 turn INTEGER NOT NULL, evidence TEXT, UNIQUE(attempt,turn)
);
CREATE TABLE ops_artifacts (
 id TEXT PRIMARY KEY, turn_id TEXT NOT NULL REFERENCES ops_turns ON DELETE CASCADE,
 stream TEXT NOT NULL, content BLOB, expires INTEGER NOT NULL
);
CREATE INDEX ops_turn ON ops_artifacts(turn_id);
ALTER TABLE http_exchanges ADD COLUMN turn_id TEXT REFERENCES ops_turns ON DELETE SET NULL;
ALTER TABLE http_exchanges ADD COLUMN ingress_id TEXT;
ALTER TABLE http_exchanges ADD COLUMN retry_after TEXT;
ALTER TABLE http_exchanges ADD COLUMN receipt_status INTEGER;
CREATE INDEX ops_http ON http_exchanges(turn_id);
CREATE VIEW latest_display AS SELECT c.* FROM execution_contexts x CROSS JOIN cell_results c
 WHERE c.id = (SELECT r.id FROM cell_results r
 WHERE r.purpose='matrix' AND r.environment_id=x.environment_id AND r.agent_id=x.agent_id AND r.provider_id=x.provider_id
 AND r.cli_mode='default' AND r.execution_context=x.context AND r.status NOT IN ('running','queued','cancelled')
 ORDER BY r.id DESC LIMIT 1);
CREATE VIEW recent_conclusions AS
 SELECT * FROM latest_display
 UNION ALL
 SELECT c.* FROM latest_display x CROSS JOIN cell_results c
 WHERE x.status IN ('pass','partial','fail') AND c.id=(
 SELECT r.id FROM cell_results r WHERE r.purpose='matrix' AND r.environment_id=x.environment_id AND r.cli_mode=x.cli_mode
 AND r.agent_id=x.agent_id AND r.provider_id=x.provider_id AND r.execution_context=x.execution_context
 AND r.scenario_set=x.scenario_set AND r.judgement_version=x.judgement_version AND r.model=x.model
 AND r.agent_version=x.agent_version AND r.binary_sha256=x.binary_sha256
 AND r.status IN ('pass','partial','fail') AND r.id<x.id ORDER BY r.id DESC LIMIT 1);

ALTER TABLE ops_jobs ADD COLUMN receipt_match TEXT NOT NULL DEFAULT 'unknown';
CREATE TABLE ops_events(
 job_id TEXT NOT NULL REFERENCES ops_jobs ON DELETE CASCADE,
 version INTEGER NOT NULL,state TEXT NOT NULL,at INTEGER NOT NULL,
 PRIMARY KEY(job_id,version)
);
CREATE TRIGGER ops_accept AFTER INSERT ON ops_jobs BEGIN
 INSERT INTO ops_events VALUES(new.id,new.version,new.state,new.created);
END;
CREATE TRIGGER ops_transition AFTER UPDATE OF state ON ops_jobs WHEN old.state!=new.state BEGIN
 INSERT INTO ops_events VALUES(new.id,new.version,new.state,new.updated);
END;
