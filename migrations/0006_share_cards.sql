-- Router share cards: every share the connected Router account may invoke,
-- imported as a selectable card. One row per (share, providerType) capability
-- group; selecting a card writes the provider x environment target.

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
