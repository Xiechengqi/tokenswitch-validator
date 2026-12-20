-- Machine registration, per-agent machine assignment and explicit per-cell
-- automation controls. M2/M3: validator operations are manual by default.

CREATE TABLE machines (
  id           INTEGER PRIMARY KEY,
  ip           TEXT NOT NULL UNIQUE,
  ssh_user     TEXT NOT NULL DEFAULT 'root',
  ssh_port     INTEGER NOT NULL DEFAULT 22,
  status       TEXT NOT NULL DEFAULT 'never_scanned',
  scan_json    TEXT NOT NULL DEFAULT '',
  last_scan_at INTEGER,
  created_at   INTEGER NOT NULL,
  updated_at   INTEGER NOT NULL
);

CREATE TABLE agent_machines (
  agent_id   INTEGER PRIMARY KEY REFERENCES agents(id) ON DELETE CASCADE,
  machine_id INTEGER NOT NULL REFERENCES machines(id) ON DELETE CASCADE,
  updated_at INTEGER NOT NULL
);

CREATE TABLE cell_controls (
  environment_id INTEGER NOT NULL REFERENCES environments(id) ON DELETE CASCADE,
  agent_id       INTEGER NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
  provider_id    INTEGER NOT NULL REFERENCES providers(id) ON DELETE CASCADE,
  auto_enabled   INTEGER NOT NULL DEFAULT 0,
  updated_at     INTEGER NOT NULL,
  PRIMARY KEY (environment_id, agent_id, provider_id)
);

-- Previously the absence of a paused row meant automatic stale scanning was
-- armed immediately after boot. The product rule is now the opposite: nothing
-- runs automatically until the operator explicitly enables both the global
-- switch and the individual cell.
INSERT OR REPLACE INTO settings (key, value) VALUES ('paused', 'true');

-- Preset CLIs are machine-bound under the remote execution model. They stay
-- visible as matrix rows but do not run locally merely because the validator
-- host happens to have a same-named binary; a machine scan enables them.
UPDATE agents
   SET enabled = 0
 WHERE preset_key IS NOT NULL
   AND NOT EXISTS (SELECT 1 FROM agent_machines WHERE agent_machines.agent_id = agents.id);
