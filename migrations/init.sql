-- Consolidated v7 baseline. Db::migrate applies v8 and subsequent upgrades.
CREATE TABLE settings (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
CREATE TABLE environments (
  id               INTEGER PRIMARY KEY,
  slug             TEXT NOT NULL UNIQUE,
  name             TEXT NOT NULL,
  router_url       TEXT NOT NULL DEFAULT '',
  default_base_url TEXT NOT NULL DEFAULT '',
  default_api_key  TEXT NOT NULL DEFAULT '',
  read_token       TEXT NOT NULL DEFAULT '',
  allow_inference  INTEGER NOT NULL DEFAULT 1,
  public           INTEGER NOT NULL DEFAULT 0,
  public_title     TEXT NOT NULL DEFAULT '',
  public_title_en  TEXT NOT NULL DEFAULT '',
  revision         INTEGER NOT NULL DEFAULT 0,
  notes            TEXT NOT NULL DEFAULT '',
  sort_order       INTEGER NOT NULL DEFAULT 0,
  created_at       INTEGER NOT NULL,
  updated_at       INTEGER NOT NULL
, admin_email TEXT NOT NULL DEFAULT '');
CREATE TABLE agents (
  id                 INTEGER PRIMARY KEY,
  key                TEXT NOT NULL UNIQUE,
  name               TEXT NOT NULL,
  client_family      TEXT NOT NULL,
  router_agent_key   TEXT NOT NULL DEFAULT '',
  protocol           TEXT NOT NULL,
  preset_key         TEXT,
  binary_path        TEXT NOT NULL,
  version_args       TEXT NOT NULL DEFAULT '--version',
  args_template      TEXT NOT NULL,
  continue_template  TEXT NOT NULL DEFAULT '',
  env_template       TEXT NOT NULL DEFAULT '',
  files_template     TEXT NOT NULL DEFAULT '',
  output_format      TEXT NOT NULL,
  timeout_secs       INTEGER NOT NULL DEFAULT 180,
  use_tap            INTEGER NOT NULL DEFAULT 1,
  enabled            INTEGER NOT NULL DEFAULT 1,
  public             INTEGER NOT NULL DEFAULT 1,
  sort_order         INTEGER NOT NULL DEFAULT 0,
  notes              TEXT NOT NULL DEFAULT '',
  last_version       TEXT NOT NULL DEFAULT '',
  last_binary_sha256 TEXT NOT NULL DEFAULT '',
  version_checked_at INTEGER,
  created_at         INTEGER NOT NULL,
  updated_at         INTEGER NOT NULL
);
CREATE TABLE agent_versions (
  id            INTEGER PRIMARY KEY,
  agent_id      INTEGER NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
  version       TEXT NOT NULL,
  binary_sha256 TEXT NOT NULL,
  first_seen_at INTEGER NOT NULL,
  UNIQUE (agent_id, version, binary_sha256)
);
CREATE TABLE providers (
  id            INTEGER PRIMARY KEY,
  key           TEXT NOT NULL UNIQUE,
  name          TEXT NOT NULL,
  name_en       TEXT NOT NULL DEFAULT '',
  provider_type TEXT NOT NULL DEFAULT '',
  family_id     TEXT NOT NULL DEFAULT '',
  icon          TEXT NOT NULL DEFAULT '',
  enabled       INTEGER NOT NULL DEFAULT 1,
  public        INTEGER NOT NULL DEFAULT 1,
  sort_order    INTEGER NOT NULL DEFAULT 0,
  notes         TEXT NOT NULL DEFAULT '',
  created_at    INTEGER NOT NULL,
  updated_at    INTEGER NOT NULL
);
CREATE TABLE targets (
  id                     INTEGER PRIMARY KEY,
  provider_id            INTEGER NOT NULL REFERENCES providers(id) ON DELETE CASCADE,
  environment_id         INTEGER NOT NULL REFERENCES environments(id) ON DELETE CASCADE,
  base_url               TEXT NOT NULL DEFAULT '',
  api_key                TEXT NOT NULL DEFAULT '',
  share_id               TEXT NOT NULL DEFAULT '',
  protocols              TEXT NOT NULL DEFAULT '',
  model_messages         TEXT NOT NULL DEFAULT '',
  model_responses        TEXT NOT NULL DEFAULT '',
  model_chat             TEXT NOT NULL DEFAULT '',
  model_generate_content TEXT NOT NULL DEFAULT '',
  min_interval_secs      INTEGER NOT NULL DEFAULT 15,
  last_check_status      TEXT NOT NULL DEFAULT '',
  last_check_at          INTEGER,
  notes                  TEXT NOT NULL DEFAULT '',
  updated_at             INTEGER NOT NULL,
  UNIQUE (provider_id, environment_id)
);
CREATE TABLE runs (
  id             INTEGER PRIMARY KEY,
  environment_id INTEGER NOT NULL REFERENCES environments(id) ON DELETE CASCADE,
  scope          TEXT NOT NULL,
  scenarios      TEXT NOT NULL,
  trigger        TEXT NOT NULL,
  status         TEXT NOT NULL,
  total          INTEGER NOT NULL DEFAULT 0,
  completed      INTEGER NOT NULL DEFAULT 0,
  router_version TEXT NOT NULL DEFAULT '',
  note           TEXT NOT NULL DEFAULT '',
  created_at     INTEGER NOT NULL,
  started_at     INTEGER,
  finished_at    INTEGER
);
CREATE TABLE cell_results (
  id               INTEGER PRIMARY KEY,
  run_id           INTEGER NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
  environment_id   INTEGER NOT NULL,
  agent_id         INTEGER NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
  provider_id      INTEGER NOT NULL REFERENCES providers(id) ON DELETE CASCADE,
  status           TEXT NOT NULL,
  summary          TEXT NOT NULL DEFAULT '',
  agent_version    TEXT NOT NULL DEFAULT '',
  binary_sha256    TEXT NOT NULL DEFAULT '',
  protocol         TEXT NOT NULL DEFAULT '',
  model            TEXT NOT NULL DEFAULT '',
  base_host        TEXT NOT NULL DEFAULT '',
  share_id         TEXT NOT NULL DEFAULT '',
  router_version   TEXT NOT NULL DEFAULT '',
  reconcile_status TEXT NOT NULL DEFAULT '',
  reconcile_detail TEXT NOT NULL DEFAULT '',
  input_tokens     INTEGER,
  output_tokens    INTEGER,
  started_at       INTEGER,
  finished_at      INTEGER,
  duration_ms      INTEGER,
  created_at       INTEGER NOT NULL
, cli_mode TEXT NOT NULL DEFAULT 'default', reconcile_attempts INTEGER NOT NULL DEFAULT 0, reconcile_after_ms INTEGER NOT NULL DEFAULT 0, judgement_version INTEGER NOT NULL DEFAULT 1);
CREATE INDEX idx_cell_latest ON cell_results(environment_id, agent_id, provider_id, id DESC);
CREATE TABLE scenario_results (
  id             INTEGER PRIMARY KEY,
  cell_result_id INTEGER NOT NULL REFERENCES cell_results(id) ON DELETE CASCADE,
  scenario       TEXT NOT NULL,
  status         TEXT NOT NULL,
  reason_code    TEXT NOT NULL DEFAULT '',
  detail         TEXT NOT NULL DEFAULT '',
  attempts       INTEGER NOT NULL DEFAULT 1,
  exit_code      INTEGER,
  duration_ms    INTEGER,
  command        TEXT NOT NULL DEFAULT '',
  expected       TEXT NOT NULL DEFAULT '',
  assistant_text TEXT NOT NULL DEFAULT '',
  tool_calls     INTEGER,
  stdout_excerpt TEXT NOT NULL DEFAULT '',
  stderr_excerpt TEXT NOT NULL DEFAULT '',
  artifact_path  TEXT NOT NULL DEFAULT '',
  created_at     INTEGER NOT NULL
, process_count INTEGER NOT NULL DEFAULT 0, terminal_request_id TEXT NOT NULL DEFAULT '', warning_count INTEGER NOT NULL DEFAULT 0, metadata_warning_count INTEGER NOT NULL DEFAULT 0, router_http_status INTEGER, finished_at INTEGER);
CREATE TABLE http_exchanges (
  id                 INTEGER PRIMARY KEY,
  scenario_result_id INTEGER NOT NULL REFERENCES scenario_results(id) ON DELETE CASCADE,
  turn               INTEGER NOT NULL DEFAULT 1,
  seq                INTEGER NOT NULL,
  method             TEXT NOT NULL,
  path               TEXT NOT NULL,
  status             INTEGER,
  request_model      TEXT NOT NULL DEFAULT '',
  is_stream          INTEGER NOT NULL DEFAULT 0,
  stream_completed   INTEGER,
  sse_events         TEXT NOT NULL DEFAULT '',
  error_code         TEXT NOT NULL DEFAULT '',
  error_excerpt      TEXT NOT NULL DEFAULT '',
  request_id         TEXT NOT NULL DEFAULT '',
  ttfb_ms            INTEGER,
  duration_ms        INTEGER,
  req_bytes          INTEGER,
  resp_bytes         INTEGER,
  started_at         INTEGER NOT NULL
);
CREATE TABLE contract_entries (
  provider_type      TEXT NOT NULL,
  client             TEXT NOT NULL,
  protocol           TEXT NOT NULL,
  client_version     TEXT NOT NULL,
  surface            TEXT NOT NULL,
  status             TEXT NOT NULL,
  verification_level TEXT NOT NULL,
  verified_at        TEXT NOT NULL,
  capabilities       TEXT NOT NULL,
  synced_at          INTEGER NOT NULL,
  PRIMARY KEY (provider_type, client, protocol, client_version)
);
CREATE TABLE audit_log (
  id       INTEGER PRIMARY KEY,
  at       INTEGER NOT NULL,
  actor_ip TEXT NOT NULL DEFAULT '',
  action   TEXT NOT NULL,
  detail   TEXT NOT NULL DEFAULT ''
);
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
CREATE TABLE share_cards (
  id                     INTEGER PRIMARY KEY,
  environment_id         INTEGER NOT NULL REFERENCES environments(id) ON DELETE CASCADE,
  share_id               TEXT NOT NULL,
  provider_type          TEXT NOT NULL,
  share_name             TEXT NOT NULL DEFAULT '',
  description            TEXT NOT NULL DEFAULT '',
  provider_name          TEXT NOT NULL DEFAULT '',
  base_url               TEXT NOT NULL DEFAULT '',
  app_type               TEXT NOT NULL DEFAULT '',
  protocols              TEXT NOT NULL DEFAULT '',
  model_messages         TEXT NOT NULL DEFAULT '',
  model_responses        TEXT NOT NULL DEFAULT '',
  model_chat             TEXT NOT NULL DEFAULT '',
  model_generate_content TEXT NOT NULL DEFAULT '',
  icon                   TEXT NOT NULL DEFAULT '',
  icon_color             TEXT NOT NULL DEFAULT '',
  family_id              TEXT NOT NULL DEFAULT '',
  access                 TEXT NOT NULL DEFAULT '',
  is_online              INTEGER NOT NULL DEFAULT 0,
  can_invoke             INTEGER NOT NULL DEFAULT 1,
  share_status           TEXT NOT NULL DEFAULT '',
  tokens_used            INTEGER NOT NULL DEFAULT 0,
  token_limit            INTEGER NOT NULL DEFAULT 0,
  parallel_limit         INTEGER NOT NULL DEFAULT 0,
  active_requests        INTEGER NOT NULL DEFAULT 0,
  requests_count         INTEGER NOT NULL DEFAULT 0,
  expires_at             TEXT NOT NULL DEFAULT '',
  present                INTEGER NOT NULL DEFAULT 1,
  first_seen_at          INTEGER NOT NULL,
  last_seen_at           INTEGER NOT NULL,
  UNIQUE (environment_id, share_id, provider_type)
);
CREATE INDEX idx_share_cards_env ON share_cards (environment_id, provider_type);
CREATE TABLE zen_share_bindings (
  environment_id INTEGER NOT NULL REFERENCES environments(id) ON DELETE CASCADE,
  share_id TEXT NOT NULL,
  app TEXT NOT NULL,
  provider_id TEXT NOT NULL,
  base_url TEXT NOT NULL,
  PRIMARY KEY(environment_id, share_id, app)
);
