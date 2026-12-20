-- Product-facing provider names. The providerType keys stay unchanged; only
-- the display labels move from client-subscription wording to upstream vendor
-- wording.

UPDATE providers
SET name = 'Anthropic',
    name_en = 'Anthropic',
    updated_at = CAST(strftime('%s','now') AS INTEGER) * 1000
WHERE key = 'claude-oauth';

UPDATE providers
SET name = 'OpenAI',
    name_en = 'OpenAI',
    updated_at = CAST(strftime('%s','now') AS INTEGER) * 1000
WHERE key = 'codex-oauth';
