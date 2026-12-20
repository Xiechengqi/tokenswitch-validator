-- Freehand agent preset. Fresh seeds contain the same row; this migration
-- materializes it for installations whose database was seeded before Freehand
-- support existed. On a brand-new database it deliberately inserts nothing:
-- seeding happens after migrations and owns the initial preset set. It starts
-- disabled like every machine-bound preset CLI and is enabled by a successful
-- machine scan.

INSERT INTO agents (
  key, name, client_family, router_agent_key, protocol, preset_key,
  binary_path, version_args, args_template, continue_template, env_template,
  files_template, output_format, timeout_secs, use_tap, enabled, public,
  sort_order, notes, last_version, last_binary_sha256, version_checked_at,
  created_at, updated_at
)
SELECT
  'freehand',
  'Freehand',
  'freehand',
  'freehand',
  'responses',
  'freehand',
  '/usr/local/bin/freehand',
  '--version',
  '--provider openai-responses
--api-base {{openai_base_url}}
--api-key-env TOKENSWITCH_API_KEY
--model {{model}}
--json
-p {{prompt}}
',
  '--provider openai-responses
--api-base {{openai_base_url}}
--api-key-env TOKENSWITCH_API_KEY
--model {{model}}
--json
--continue
-p {{prompt}}
',
  'TOKENSWITCH_API_KEY={{api_key}}
FREEHAND_HOME={{home}}/.freehand
',
  '',
  'generic_json',
  180,
  1,
  0,
  1,
  70,
  '',
  '',
  '',
  NULL,
  CAST(strftime('%s','now') AS INTEGER) * 1000,
  CAST(strftime('%s','now') AS INTEGER) * 1000
WHERE EXISTS (SELECT 1 FROM agents)
  AND NOT EXISTS (SELECT 1 FROM agents WHERE key = 'freehand');
