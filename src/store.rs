//! Data access layer for configuration rows, settings, and matrix-cell reads.
//!
//! `id`, `revision`, `created_at` and `updated_at` are owned by this layer on
//! writes: insert functions ignore the values in the model structs, and update
//! functions never copy `revision` back into the database. Secret fields are
//! write-only on update and are controlled by `KeyUpdate`.

use crate::models::{
    Agent, CellResult, CellStatus, Environment, KeyUpdate, Machine, OutputFormat, Protocol,
    Provider, ReconcileStatus, Scenario, Settings, ShareCard, Target,
};
use anyhow::{ensure, Result};
use rusqlite::{params, Connection, OptionalExtension, Row};
// Individual store operations can join a larger atomic import. The outer
// transaction owns rollback when an inner operation propagates an error.
struct WriteScope<'a>(&'a Connection, Option<rusqlite::Transaction<'a>>);
impl<'a> WriteScope<'a> {
    fn begin(c: &'a Connection) -> rusqlite::Result<Self> {
        Ok(Self(
            c,
            if c.is_autocommit() {
                Some(c.unchecked_transaction()?)
            } else {
                None
            },
        ))
    }
    fn commit(self) -> rusqlite::Result<()> {
        if let Some(tx) = self.1 {
            tx.commit()?;
        }
        Ok(())
    }
}
impl std::ops::Deref for WriteScope<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        self.0
    }
}

/// Environment slugs are URL identifiers: `^[a-z0-9-]{1,32}$`.
pub fn valid_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= 32
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Increment one environment's public-view revision.
///
/// This function deliberately does not open its own transaction. Write paths
/// in this module call it inside their `unchecked_transaction`, so the data
/// change and the revision change commit or roll back together.
pub fn bump_revision(conn: &Connection, env_id: i64) -> Result<()> {
    let rows = conn.execute(
        "UPDATE environments SET revision = revision + 1 WHERE id = ?1",
        [env_id],
    )?;
    ensure!(rows == 1, "environment {} not found", env_id);
    Ok(())
}

/// Increment every environment's public-view revision.
///
/// Agent and provider rows are matrix axes, so changing them changes every
/// environment's public view.
pub fn bump_all_revisions(conn: &Connection) -> Result<()> {
    conn.execute("UPDATE environments SET revision = revision + 1", [])?;
    Ok(())
}

fn invalid_enum(column: usize, name: &'static str) -> rusqlite::Error {
    rusqlite::Error::InvalidColumnType(column, name.to_string(), rusqlite::types::Type::Text)
}

const ENVIRONMENT_COLUMNS: &str = "id, slug, name, router_url, admin_email, default_base_url, default_api_key, \
     read_token, allow_inference, public, public_title, public_title_en, revision, notes, sort_order";

fn environment_from_row(row: &Row<'_>) -> rusqlite::Result<Environment> {
    Ok(Environment {
        id: row.get(0)?,
        slug: row.get(1)?,
        name: row.get(2)?,
        router_url: row.get(3)?,
        admin_email: row.get(4)?,
        default_base_url: row.get(5)?,
        default_api_key: row.get(6)?,
        read_token: row.get(7)?,
        allow_inference: row.get(8)?,
        public: row.get(9)?,
        public_title: row.get(10)?,
        public_title_en: row.get(11)?,
        revision: row.get(12)?,
        notes: row.get(13)?,
        sort_order: row.get(14)?,
    })
}

/// Insert an environment and return its id. The initial revision is 1: creating
/// a public environment is itself a public-view change, and using one uniform
/// write path keeps the bump atomic with the insert.
pub fn insert_environment(conn: &Connection, env: &Environment, now: i64) -> Result<i64> {
    ensure!(valid_slug(&env.slug), "invalid environment slug");
    let tx = WriteScope::begin(conn)?;
    tx.execute(
        "INSERT INTO environments (
           slug, name, router_url, admin_email, default_base_url, default_api_key, read_token,
           allow_inference, public, public_title, public_title_en, revision, notes,
           sort_order, created_at, updated_at
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,0,?12,?13,?14,?14)",
        params![
            env.slug,
            env.name,
            env.router_url,
            env.admin_email,
            env.default_base_url,
            env.default_api_key,
            env.read_token,
            env.allow_inference,
            env.public,
            env.public_title,
            env.public_title_en,
            env.notes,
            env.sort_order,
            now,
        ],
    )?;
    let id = tx.last_insert_rowid();
    bump_revision(&tx, id)?;
    tx.commit()?;
    Ok(id)
}

/// Update an environment. `default_api_key` and `read_token` control the two
/// secret columns; the corresponding strings in `env` are ignored.
pub fn update_environment(
    conn: &Connection,
    env: &Environment,
    default_api_key: KeyUpdate,
    read_token: KeyUpdate,
    now: i64,
) -> Result<bool> {
    ensure!(valid_slug(&env.slug), "invalid environment slug");
    let tx = WriteScope::begin(conn)?;
    let current = tx
        .query_row(
            "SELECT default_api_key, read_token FROM environments WHERE id = ?1",
            [env.id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    let Some((current_api_key, current_read_token)) = current else {
        return Ok(false);
    };
    let api_key = default_api_key.apply(&current_api_key);
    let token = read_token.apply(&current_read_token);
    let rows = tx.execute(
        "UPDATE environments SET
           slug = ?2, name = ?3, router_url = ?4, admin_email = ?5, default_base_url = ?6,
           default_api_key = ?7, read_token = ?8, allow_inference = ?9,
           public = ?10, public_title = ?11, public_title_en = ?12,
           notes = ?13, sort_order = ?14, updated_at = ?15
         WHERE id = ?1",
        params![
            env.id,
            env.slug,
            env.name,
            env.router_url,
            env.admin_email,
            env.default_base_url,
            api_key,
            token,
            env.allow_inference,
            env.public,
            env.public_title,
            env.public_title_en,
            env.notes,
            env.sort_order,
            now,
        ],
    )?;
    if rows == 0 {
        return Ok(false);
    }
    bump_revision(&tx, env.id)?;
    tx.commit()?;
    Ok(true)
}

/// Delete an environment. Its revision row disappears with it, so there is no
/// useful per-environment revision left to bump; the transaction still keeps
/// the delete and its cascades atomic.
pub fn delete_environment(conn: &Connection, id: i64) -> Result<bool> {
    let tx = WriteScope::begin(conn)?;
    let rows = tx.execute("DELETE FROM environments WHERE id = ?1", [id])?;
    tx.commit()?;
    Ok(rows > 0)
}

pub fn get_environment(conn: &Connection, id: i64) -> Result<Option<Environment>> {
    let sql = format!(
        "SELECT {} FROM environments WHERE id = ?1",
        ENVIRONMENT_COLUMNS
    );
    Ok(conn
        .query_row(&sql, [id], environment_from_row)
        .optional()?)
}

pub fn get_environment_by_slug(conn: &Connection, slug: &str) -> Result<Option<Environment>> {
    let sql = format!(
        "SELECT {} FROM environments WHERE slug = ?1",
        ENVIRONMENT_COLUMNS
    );
    Ok(conn
        .query_row(&sql, [slug], environment_from_row)
        .optional()?)
}

pub fn list_environments(conn: &Connection) -> Result<Vec<Environment>> {
    let sql = format!(
        "SELECT {} FROM environments ORDER BY sort_order, id",
        ENVIRONMENT_COLUMNS
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], environment_from_row)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

const AGENT_COLUMNS: &str =
    "id, key, name, client_family, router_agent_key, protocol, preset_key, \
     binary_path, version_args, args_template, continue_template, env_template, files_template, \
     output_format, timeout_secs, use_tap, enabled, public, sort_order, notes, last_version, \
     last_binary_sha256, version_checked_at";

fn agent_from_row(row: &Row<'_>) -> rusqlite::Result<Agent> {
    let protocol_text: String = row.get(5)?;
    let protocol = Protocol::parse(&protocol_text).ok_or_else(|| invalid_enum(5, "protocol"))?;
    let output_text: String = row.get(13)?;
    let output_format =
        OutputFormat::parse(&output_text).ok_or_else(|| invalid_enum(13, "output_format"))?;
    Ok(Agent {
        id: row.get(0)?,
        key: row.get(1)?,
        name: row.get(2)?,
        client_family: row.get(3)?,
        router_agent_key: row.get(4)?,
        protocol,
        preset_key: row.get(6)?,
        binary_path: row.get(7)?,
        version_args: row.get(8)?,
        args_template: row.get(9)?,
        continue_template: row.get(10)?,
        env_template: row.get(11)?,
        files_template: row.get(12)?,
        output_format,
        timeout_secs: row.get(14)?,
        use_tap: row.get(15)?,
        enabled: row.get(16)?,
        public: row.get(17)?,
        sort_order: row.get(18)?,
        notes: row.get(19)?,
        last_version: row.get(20)?,
        last_binary_sha256: row.get(21)?,
        version_checked_at: row.get(22)?,
    })
}

pub fn insert_agent(conn: &Connection, agent: &Agent, now: i64) -> Result<i64> {
    let tx = WriteScope::begin(conn)?;
    tx.execute(
        "INSERT INTO agents (
           key, name, client_family, router_agent_key, protocol, preset_key, binary_path,
           version_args, args_template, continue_template, env_template, files_template,
           output_format, timeout_secs, use_tap, enabled, public, sort_order, notes,
           last_version, last_binary_sha256, version_checked_at, created_at, updated_at
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?23)",
        params![
            agent.key,
            agent.name,
            agent.client_family,
            agent.router_agent_key,
            agent.protocol.as_str(),
            agent.preset_key,
            agent.binary_path,
            agent.version_args,
            agent.args_template,
            agent.continue_template,
            agent.env_template,
            agent.files_template,
            agent.output_format.as_str(),
            agent.timeout_secs,
            agent.use_tap,
            agent.enabled,
            agent.public,
            agent.sort_order,
            agent.notes,
            agent.last_version,
            agent.last_binary_sha256,
            agent.version_checked_at,
            now,
        ],
    )?;
    let id = tx.last_insert_rowid();
    bump_all_revisions(&tx)?;
    tx.commit()?;
    Ok(id)
}

pub fn update_agent(conn: &Connection, agent: &Agent, now: i64) -> Result<bool> {
    let tx = WriteScope::begin(conn)?;
    let rows = tx.execute(
        "UPDATE agents SET
           key = ?2, name = ?3, client_family = ?4, router_agent_key = ?5,
           protocol = ?6, preset_key = ?7, binary_path = ?8, version_args = ?9,
           args_template = ?10, continue_template = ?11, env_template = ?12,
           files_template = ?13, output_format = ?14, timeout_secs = ?15,
           use_tap = ?16, enabled = ?17, public = ?18, sort_order = ?19,
           notes = ?20, last_version = ?21, last_binary_sha256 = ?22,
           version_checked_at = ?23, updated_at = ?24
         WHERE id = ?1",
        params![
            agent.id,
            agent.key,
            agent.name,
            agent.client_family,
            agent.router_agent_key,
            agent.protocol.as_str(),
            agent.preset_key,
            agent.binary_path,
            agent.version_args,
            agent.args_template,
            agent.continue_template,
            agent.env_template,
            agent.files_template,
            agent.output_format.as_str(),
            agent.timeout_secs,
            agent.use_tap,
            agent.enabled,
            agent.public,
            agent.sort_order,
            agent.notes,
            agent.last_version,
            agent.last_binary_sha256,
            agent.version_checked_at,
            now,
        ],
    )?;
    if rows == 0 {
        return Ok(false);
    }
    bump_all_revisions(&tx)?;
    tx.commit()?;
    Ok(true)
}

pub fn delete_agent(conn: &Connection, id: i64) -> Result<bool> {
    let tx = WriteScope::begin(conn)?;
    let rows = tx.execute("DELETE FROM agents WHERE id = ?1", [id])?;
    if rows > 0 {
        bump_all_revisions(&tx)?;
    }
    tx.commit()?;
    Ok(rows > 0)
}

// ---------------------------------------------------------------------------
// Machines and per-agent assignment (M2)
// ---------------------------------------------------------------------------

const MACHINE_COLUMNS: &str = "id, ip, ssh_user, ssh_port, status, scan_json, last_scan_at";

fn machine_from_row(row: &Row<'_>) -> rusqlite::Result<Machine> {
    Ok(Machine {
        id: row.get(0)?,
        ip: row.get(1)?,
        ssh_user: row.get(2)?,
        ssh_port: row.get(3)?,
        status: row.get(4)?,
        scan_json: row.get(5)?,
        last_scan_at: row.get(6)?,
    })
}

pub fn upsert_machine(conn: &Connection, ip: &str, ssh_port: i64, now: i64) -> Result<i64> {
    let ip = ip.trim();
    ensure!(!ip.is_empty(), "machine ip must not be empty");
    ensure!(
        (1..=65535).contains(&ssh_port),
        "machine ssh port must be within 1-65535"
    );
    conn.execute(
        "INSERT INTO machines (ip, ssh_port, created_at, updated_at) VALUES (?1, ?2, ?3, ?3)
         ON CONFLICT(ip) DO UPDATE SET ssh_port = excluded.ssh_port, updated_at = excluded.updated_at",
        params![ip, ssh_port, now],
    )?;
    Ok(conn.query_row("SELECT id FROM machines WHERE ip = ?1", [ip], |r| r.get(0))?)
}

pub fn update_machine_scan(
    conn: &Connection,
    id: i64,
    status: &str,
    scan_json: &str,
    now: i64,
) -> Result<()> {
    conn.execute(
        "UPDATE machines SET status = ?2, scan_json = ?3, last_scan_at = ?4, updated_at = ?4 WHERE id = ?1",
        params![id, status, scan_json, now],
    )?;
    Ok(())
}

pub fn get_machine(conn: &Connection, id: i64) -> Result<Option<Machine>> {
    let sql = format!("SELECT {} FROM machines WHERE id = ?1", MACHINE_COLUMNS);
    Ok(conn.query_row(&sql, [id], machine_from_row).optional()?)
}

pub fn list_machines(conn: &Connection) -> Result<Vec<Machine>> {
    let sql = format!("SELECT {} FROM machines ORDER BY ip, id", MACHINE_COLUMNS);
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], machine_from_row)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub fn delete_machine(conn: &Connection, id: i64) -> Result<bool> {
    let tx = WriteScope::begin(conn)?;
    // Without its machine a remote path must never silently become a local
    // path on the validator host. Disable affected rows before cascading the
    // assignment rows away.
    tx.execute(
        "UPDATE agents SET enabled = 0, updated_at = ?2
         WHERE id IN (SELECT agent_id FROM agent_machines WHERE machine_id = ?1)",
        params![id, crate::util::now_millis()],
    )?;
    let rows = tx.execute("DELETE FROM machines WHERE id = ?1", [id])?;
    if rows > 0 {
        bump_all_revisions(&tx)?;
    }
    tx.commit()?;
    Ok(rows > 0)
}

pub fn assign_agent_machine(
    conn: &Connection,
    agent_id: i64,
    machine_id: i64,
    now: i64,
) -> Result<()> {
    conn.execute(
        "INSERT INTO agent_machines (agent_id, machine_id, updated_at) VALUES (?1, ?2, ?3)
         ON CONFLICT(agent_id) DO UPDATE SET machine_id = excluded.machine_id, updated_at = excluded.updated_at",
        params![agent_id, machine_id, now],
    )?;
    Ok(())
}

pub fn machine_for_agent(conn: &Connection, agent_id: i64) -> Result<Option<Machine>> {
    let sql = format!(
        "SELECT {cols} FROM machines m JOIN agent_machines am ON am.machine_id = m.id WHERE am.agent_id = ?1",
        cols = MACHINE_COLUMNS
            .split(", ")
            .map(|c| format!("m.{}", c))
            .collect::<Vec<_>>()
            .join(", ")
    );
    Ok(conn
        .query_row(&sql, [agent_id], machine_from_row)
        .optional()?)
}

pub fn agent_machine_pairs(conn: &Connection) -> Result<Vec<(i64, i64)>> {
    let mut stmt = conn.prepare("SELECT agent_id, machine_id FROM agent_machines")?;
    let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

// ---------------------------------------------------------------------------
// Explicit per-cell automation controls
// ---------------------------------------------------------------------------

pub fn set_cell_auto_enabled(
    conn: &Connection,
    environment_id: i64,
    agent_id: i64,
    provider_id: i64,
    enabled: bool,
    now: i64,
) -> Result<()> {
    conn.execute(
        "INSERT INTO cell_controls (environment_id, agent_id, provider_id, auto_enabled, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(environment_id, agent_id, provider_id)
         DO UPDATE SET auto_enabled = excluded.auto_enabled, updated_at = excluded.updated_at",
        params![environment_id, agent_id, provider_id, enabled, now],
    )?;
    Ok(())
}

/// Every explicit per-cell automation state of one environment, keyed by
/// `(agent_id, provider_id)`. Cells without a row are absent here; their
/// effective state is the native-pair default, which only the caller can
/// compute because it needs the agent/provider rows.
pub fn cell_auto_states(
    conn: &Connection,
    environment_id: i64,
) -> Result<std::collections::HashMap<(i64, i64), bool>> {
    let mut stmt = conn.prepare(
        "SELECT agent_id, provider_id, auto_enabled FROM cell_controls WHERE environment_id = ?1",
    )?;
    let rows = stmt.query_map([environment_id], |row| {
        Ok((
            (row.get::<_, i64>(0)?, row.get::<_, i64>(1)?),
            row.get::<_, bool>(2)?,
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<std::collections::HashMap<_, _>>>()?)
}

pub fn get_agent(conn: &Connection, id: i64) -> Result<Option<Agent>> {
    let sql = format!("SELECT {} FROM agents WHERE id = ?1", AGENT_COLUMNS);
    Ok(conn.query_row(&sql, [id], agent_from_row).optional()?)
}

pub fn list_agents(conn: &Connection) -> Result<Vec<Agent>> {
    let sql = format!(
        "SELECT {} FROM agents ORDER BY sort_order, id",
        AGENT_COLUMNS
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], agent_from_row)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

const PROVIDER_COLUMNS: &str = "id, key, name, name_en, provider_type, family_id, icon, enabled, \
     public, sort_order, notes";

fn provider_from_row(row: &Row<'_>) -> rusqlite::Result<Provider> {
    Ok(Provider {
        id: row.get(0)?,
        key: row.get(1)?,
        name: row.get(2)?,
        name_en: row.get(3)?,
        provider_type: row.get(4)?,
        family_id: row.get(5)?,
        icon: row.get(6)?,
        enabled: row.get(7)?,
        public: row.get(8)?,
        sort_order: row.get(9)?,
        notes: row.get(10)?,
    })
}

pub fn insert_provider(conn: &Connection, provider: &Provider, now: i64) -> Result<i64> {
    let tx = WriteScope::begin(conn)?;
    tx.execute(
        "INSERT INTO providers (
           key, name, name_en, provider_type, family_id, icon, enabled, public,
           sort_order, notes, created_at, updated_at
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?11)",
        params![
            provider.key,
            provider.name,
            provider.name_en,
            provider.provider_type,
            provider.family_id,
            provider.icon,
            provider.enabled,
            provider.public,
            provider.sort_order,
            provider.notes,
            now,
        ],
    )?;
    let id = tx.last_insert_rowid();
    bump_all_revisions(&tx)?;
    tx.commit()?;
    Ok(id)
}

pub fn update_provider(conn: &Connection, provider: &Provider, now: i64) -> Result<bool> {
    let tx = WriteScope::begin(conn)?;
    let rows = tx.execute(
        "UPDATE providers SET
           key = ?2, name = ?3, name_en = ?4, provider_type = ?5, family_id = ?6,
           icon = ?7, enabled = ?8, public = ?9, sort_order = ?10, notes = ?11,
           updated_at = ?12
         WHERE id = ?1",
        params![
            provider.id,
            provider.key,
            provider.name,
            provider.name_en,
            provider.provider_type,
            provider.family_id,
            provider.icon,
            provider.enabled,
            provider.public,
            provider.sort_order,
            provider.notes,
            now,
        ],
    )?;
    if rows == 0 {
        return Ok(false);
    }
    bump_all_revisions(&tx)?;
    tx.commit()?;
    Ok(true)
}

pub fn delete_provider(conn: &Connection, id: i64) -> Result<bool> {
    let tx = WriteScope::begin(conn)?;
    let rows = tx.execute("DELETE FROM providers WHERE id = ?1", [id])?;
    if rows > 0 {
        bump_all_revisions(&tx)?;
    }
    tx.commit()?;
    Ok(rows > 0)
}

pub fn get_provider(conn: &Connection, id: i64) -> Result<Option<Provider>> {
    let sql = format!("SELECT {} FROM providers WHERE id = ?1", PROVIDER_COLUMNS);
    Ok(conn.query_row(&sql, [id], provider_from_row).optional()?)
}

pub fn list_providers(conn: &Connection) -> Result<Vec<Provider>> {
    let sql = format!(
        "SELECT {} FROM providers ORDER BY sort_order, id",
        PROVIDER_COLUMNS
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], provider_from_row)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

const TARGET_COLUMNS: &str = "id, provider_id, environment_id, base_url, api_key, share_id, \
     protocols, model_messages, model_responses, model_chat, model_generate_content, \
     min_interval_secs, last_check_status, last_check_at, notes, updated_at";

fn target_from_row(row: &Row<'_>) -> rusqlite::Result<Target> {
    let protocols_csv: String = row.get(6)?;
    Ok(Target {
        id: row.get(0)?,
        provider_id: row.get(1)?,
        environment_id: row.get(2)?,
        base_url: row.get(3)?,
        api_key: row.get(4)?,
        share_id: row.get(5)?,
        protocols: Target::protocols_from_csv(&protocols_csv),
        model_messages: row.get(7)?,
        model_responses: row.get(8)?,
        model_chat: row.get(9)?,
        model_generate_content: row.get(10)?,
        min_interval_secs: row.get(11)?,
        last_check_status: row.get(12)?,
        last_check_at: row.get(13)?,
        notes: row.get(14)?,
        updated_at: row.get(15)?,
    })
}

pub fn insert_target(conn: &Connection, target: &Target, now: i64) -> Result<i64> {
    let protocols = target.protocols_csv();
    let tx = WriteScope::begin(conn)?;
    tx.execute(
        "INSERT INTO targets (
           provider_id, environment_id, base_url, api_key, share_id, protocols,
           model_messages, model_responses, model_chat, model_generate_content,
           min_interval_secs, last_check_status, last_check_at, notes, updated_at
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)",
        params![
            target.provider_id,
            target.environment_id,
            target.base_url,
            target.api_key,
            target.share_id,
            protocols,
            target.model_messages,
            target.model_responses,
            target.model_chat,
            target.model_generate_content,
            target.min_interval_secs,
            target.last_check_status,
            target.last_check_at,
            target.notes,
            now,
        ],
    )?;
    let id = tx.last_insert_rowid();
    bump_revision(&tx, target.environment_id)?;
    tx.commit()?;
    Ok(id)
}

/// Update a target. `api_key` controls the secret column; `target.api_key` is
/// ignored. If the row is moved to another environment, both the old and the
/// new environment revisions are incremented in the same transaction.
pub fn update_target(
    conn: &Connection,
    target: &Target,
    api_key: KeyUpdate,
    now: i64,
) -> Result<bool> {
    let protocols = target.protocols_csv();
    let tx = WriteScope::begin(conn)?;
    let current = tx
        .query_row(
            "SELECT environment_id, api_key FROM targets WHERE id = ?1",
            [target.id],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    let Some((old_environment_id, current_api_key)) = current else {
        return Ok(false);
    };
    let key = api_key.apply(&current_api_key);
    let rows = tx.execute(
        "UPDATE targets SET
           provider_id = ?2, environment_id = ?3, base_url = ?4, api_key = ?5,
           share_id = ?6, protocols = ?7, model_messages = ?8, model_responses = ?9,
           model_chat = ?10, model_generate_content = ?11, min_interval_secs = ?12,
           last_check_status = ?13, last_check_at = ?14, notes = ?15, updated_at = ?16
         WHERE id = ?1",
        params![
            target.id,
            target.provider_id,
            target.environment_id,
            target.base_url,
            key,
            target.share_id,
            protocols,
            target.model_messages,
            target.model_responses,
            target.model_chat,
            target.model_generate_content,
            target.min_interval_secs,
            target.last_check_status,
            target.last_check_at,
            target.notes,
            now,
        ],
    )?;
    if rows == 0 {
        return Ok(false);
    }
    bump_revision(&tx, old_environment_id)?;
    if target.environment_id != old_environment_id {
        bump_revision(&tx, target.environment_id)?;
    }
    tx.commit()?;
    Ok(true)
}

pub fn delete_target(conn: &Connection, id: i64) -> Result<bool> {
    let tx = WriteScope::begin(conn)?;
    let environment_id = tx
        .query_row(
            "SELECT environment_id FROM targets WHERE id = ?1",
            [id],
            |row| row.get::<_, i64>(0),
        )
        .optional()?;
    let Some(environment_id) = environment_id else {
        return Ok(false);
    };
    let rows = tx.execute("DELETE FROM targets WHERE id = ?1", [id])?;
    if rows == 0 {
        return Ok(false);
    }
    bump_revision(&tx, environment_id)?;
    tx.commit()?;
    Ok(true)
}

pub fn get_target(conn: &Connection, id: i64) -> Result<Option<Target>> {
    let sql = format!("SELECT {} FROM targets WHERE id = ?1", TARGET_COLUMNS);
    Ok(conn.query_row(&sql, [id], target_from_row).optional()?)
}

pub fn get_target_by_pair(
    conn: &Connection,
    provider_id: i64,
    environment_id: i64,
) -> Result<Option<Target>> {
    let sql = format!(
        "SELECT {} FROM targets WHERE provider_id = ?1 AND environment_id = ?2",
        TARGET_COLUMNS
    );
    Ok(conn
        .query_row(&sql, [provider_id, environment_id], target_from_row)
        .optional()?)
}

pub fn list_targets(conn: &Connection) -> Result<Vec<Target>> {
    let sql = format!(
        "SELECT {} FROM targets ORDER BY environment_id, provider_id",
        TARGET_COLUMNS
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], target_from_row)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub fn list_targets_for_environment(conn: &Connection, environment_id: i64) -> Result<Vec<Target>> {
    let sql = format!(
        "SELECT {} FROM targets WHERE environment_id = ?1 ORDER BY provider_id",
        TARGET_COLUMNS
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([environment_id], target_from_row)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub fn list_targets_for_provider(conn: &Connection, provider_id: i64) -> Result<Vec<Target>> {
    let sql = format!(
        "SELECT {} FROM targets WHERE provider_id = ?1 ORDER BY environment_id",
        TARGET_COLUMNS
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([provider_id], target_from_row)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

// ---------------------------------------------------------------------------
// Share cards: the selectable Router shares imported per environment.
// ---------------------------------------------------------------------------

const SHARE_CARD_COLUMNS: &str = "id, environment_id, share_id, provider_type, share_name, \
     description, provider_name, base_url, app_type, protocols, model_messages, model_responses, \
     model_chat, model_generate_content, icon, icon_color, family_id, access, is_online, \
     can_invoke, share_status, tokens_used, token_limit, parallel_limit, active_requests, \
     requests_count, expires_at, present, first_seen_at, last_seen_at";

fn share_card_from_row(row: &Row<'_>) -> rusqlite::Result<ShareCard> {
    let protocols_csv: String = row.get(9)?;
    Ok(ShareCard {
        id: row.get(0)?,
        environment_id: row.get(1)?,
        share_id: row.get(2)?,
        provider_type: row.get(3)?,
        share_name: row.get(4)?,
        description: row.get(5)?,
        provider_name: row.get(6)?,
        base_url: row.get(7)?,
        app_type: row.get(8)?,
        protocols: Target::protocols_from_csv(&protocols_csv),
        model_messages: row.get(10)?,
        model_responses: row.get(11)?,
        model_chat: row.get(12)?,
        model_generate_content: row.get(13)?,
        icon: row.get(14)?,
        icon_color: row.get(15)?,
        family_id: row.get(16)?,
        access: row.get(17)?,
        is_online: row.get(18)?,
        can_invoke: row.get(19)?,
        share_status: row.get(20)?,
        tokens_used: row.get(21)?,
        token_limit: row.get(22)?,
        parallel_limit: row.get(23)?,
        active_requests: row.get(24)?,
        requests_count: row.get(25)?,
        expires_at: row.get(26)?,
        present: row.get(27)?,
        first_seen_at: row.get(28)?,
        last_seen_at: row.get(29)?,
    })
}

/// Insert or refresh one card, keyed by (environment, share, providerType).
/// `first_seen_at` survives upserts; `last_seen_at` and `present` always move
/// forward. Returns (row id, created).
pub fn upsert_share_card(conn: &Connection, card: &ShareCard, now: i64) -> Result<(i64, bool)> {
    let protocols = card.protocols_csv();
    let existing = conn
        .query_row(
            "SELECT id FROM share_cards WHERE environment_id = ?1 AND share_id = ?2 AND provider_type = ?3",
            params![card.environment_id, card.share_id, card.provider_type],
            |row| row.get::<_, i64>(0),
        )
        .optional()?;
    if let Some(id) = existing {
        conn.execute(
            "UPDATE share_cards SET
               share_name = ?2, description = ?3, provider_name = ?4, base_url = ?5,
               app_type = ?6, protocols = ?7, model_messages = ?8, model_responses = ?9,
               model_chat = ?10, model_generate_content = ?11, icon = ?12, icon_color = ?13,
               family_id = ?14, access = ?15, is_online = ?16, can_invoke = ?17,
               share_status = ?18, tokens_used = ?19, token_limit = ?20, parallel_limit = ?21,
               active_requests = ?22, requests_count = ?23, expires_at = ?24, present = 1,
               last_seen_at = ?25
             WHERE id = ?1",
            params![
                id,
                card.share_name,
                card.description,
                card.provider_name,
                card.base_url,
                card.app_type,
                protocols,
                card.model_messages,
                card.model_responses,
                card.model_chat,
                card.model_generate_content,
                card.icon,
                card.icon_color,
                card.family_id,
                card.access,
                card.is_online,
                card.can_invoke,
                card.share_status,
                card.tokens_used,
                card.token_limit,
                card.parallel_limit,
                card.active_requests,
                card.requests_count,
                card.expires_at,
                now,
            ],
        )?;
        return Ok((id, false));
    }
    conn.execute(
        "INSERT INTO share_cards (
           environment_id, share_id, provider_type, share_name, description, provider_name,
           base_url, app_type, protocols, model_messages, model_responses, model_chat,
           model_generate_content, icon, icon_color, family_id, access, is_online, can_invoke,
           share_status, tokens_used, token_limit, parallel_limit, active_requests,
           requests_count, expires_at, present, first_seen_at, last_seen_at
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?28)",
        params![
            card.environment_id,
            card.share_id,
            card.provider_type,
            card.share_name,
            card.description,
            card.provider_name,
            card.base_url,
            card.app_type,
            protocols,
            card.model_messages,
            card.model_responses,
            card.model_chat,
            card.model_generate_content,
            card.icon,
            card.icon_color,
            card.family_id,
            card.access,
            card.is_online,
            card.can_invoke,
            card.share_status,
            card.tokens_used,
            card.token_limit,
            card.parallel_limit,
            card.active_requests,
            card.requests_count,
            card.expires_at,
            card.present,
            now,
        ],
    )?;
    Ok((conn.last_insert_rowid(), true))
}

/// After a sync, rows of this environment whose (share_id, provider_type) is
/// not in `seen` are stale and deleted outright — a Share that disappeared
/// upstream must not linger as a ghost. Legacy ghost rows (`present = 0`)
/// are cleaned up here as well. Returns the deleted rows so the caller can
/// re-home targets that referenced them.
pub fn retire_absent_share_cards(
    conn: &Connection,
    environment_id: i64,
    seen: &std::collections::HashSet<(String, String)>,
) -> Result<Vec<(String, String)>> {
    let mut stmt = conn
        .prepare("SELECT id, share_id, provider_type FROM share_cards WHERE environment_id = ?1")?;
    let rows = stmt
        .query_map([environment_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut deleted = Vec::new();
    for (id, share_id, provider_type) in rows {
        if seen.contains(&(share_id.clone(), provider_type.clone())) {
            continue;
        }
        conn.execute("DELETE FROM share_cards WHERE id = ?1", [id])?;
        deleted.push((share_id, provider_type));
    }
    Ok(deleted)
}

pub fn get_share_card(conn: &Connection, id: i64) -> Result<Option<ShareCard>> {
    let sql = format!(
        "SELECT {} FROM share_cards WHERE id = ?1",
        SHARE_CARD_COLUMNS
    );
    Ok(conn.query_row(&sql, [id], share_card_from_row).optional()?)
}

pub fn list_share_cards(conn: &Connection) -> Result<Vec<ShareCard>> {
    let sql = format!(
        "SELECT {} FROM share_cards ORDER BY environment_id, provider_type, share_id",
        SHARE_CARD_COLUMNS
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], share_card_from_row)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub fn list_share_cards_for_environment(
    conn: &Connection,
    environment_id: i64,
) -> Result<Vec<ShareCard>> {
    let sql = format!(
        "SELECT {} FROM share_cards WHERE environment_id = ?1 ORDER BY provider_type, share_id",
        SHARE_CARD_COLUMNS
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([environment_id], share_card_from_row)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

const CELL_COLUMNS: &str = "id, run_id, environment_id, agent_id, provider_id, status, summary, \
     agent_version, binary_sha256, protocol, model, base_host, share_id, router_version, \
     reconcile_status, reconcile_detail, input_tokens, output_tokens, started_at, finished_at, \
     duration_ms, created_at";

fn cell_result_from_row(row: &Row<'_>) -> rusqlite::Result<CellResult> {
    let status_text: String = row.get(5)?;
    let reconcile_text: String = row.get(14)?;
    let reconcile_status = if reconcile_text.is_empty() {
        None
    } else {
        Some(
            ReconcileStatus::parse(&reconcile_text)
                .ok_or_else(|| invalid_enum(14, "reconcile_status"))?,
        )
    };
    Ok(CellResult {
        id: row.get(0)?,
        run_id: row.get(1)?,
        environment_id: row.get(2)?,
        agent_id: row.get(3)?,
        provider_id: row.get(4)?,
        status: CellStatus::parse(&status_text),
        summary: row.get(6)?,
        agent_version: row.get(7)?,
        binary_sha256: row.get(8)?,
        protocol: row.get(9)?,
        model: row.get(10)?,
        base_host: row.get(11)?,
        share_id: row.get(12)?,
        router_version: row.get(13)?,
        reconcile_status,
        reconcile_detail: row.get(15)?,
        input_tokens: row.get(16)?,
        output_tokens: row.get(17)?,
        started_at: row.get(18)?,
        finished_at: row.get(19)?,
        duration_ms: row.get(20)?,
        created_at: row.get(21)?,
    })
}

/// Return the newest result for every `(agent_id, provider_id)` cell in one
/// environment. The grouping keys and `MAX(id)` match `idx_cell_latest`, whose
/// columns are `(environment_id, agent_id, provider_id, id DESC)`.
pub fn execution_context(conn: &Connection, env: i64, agent: i64, provider: i64) -> Result<String> {
    Ok(conn.query_row("SELECT context FROM execution_contexts WHERE environment_id=?1 AND agent_id=?2 AND provider_id=?3",params![env,agent,provider],|row|row.get(0)).optional()?.unwrap_or_default())
}

pub fn conclusions(conn: &Connection, env: i64) -> Result<Vec<CellResult>> {
    let mut stmt=conn.prepare(&format!("SELECT {CELL_COLUMNS} FROM recent_conclusions WHERE environment_id=?1 AND cli_mode='default' ORDER BY id DESC"))?;
    let rows = stmt.query_map([env], cell_result_from_row)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub fn latest_cell_results(conn: &Connection, env_id: i64) -> Result<Vec<CellResult>> {
    latest_cell_results_in_mode(conn, env_id, "default")
}

pub fn cell_result_in_mode(
    conn: &Connection,
    env: i64,
    agent: i64,
    provider: i64,
    mode: &str,
    run: Option<i64>,
) -> Result<Option<CellResult>> {
    let sql = format!(
        "SELECT {CELL_COLUMNS} FROM cell_results
         WHERE environment_id=?1 AND agent_id=?2 AND provider_id=?3
           AND purpose='matrix' AND cli_mode=?4 AND (run_id=?5 OR (?5 IS NULL AND status NOT IN ('running','queued','cancelled') AND id IN (SELECT id FROM current_results WHERE environment_id=?1 AND agent_id=?2 AND provider_id=?3)))
         ORDER BY id DESC LIMIT 1"
    );
    Ok(conn
        .query_row(
            &sql,
            params![env, agent, provider, mode, run],
            cell_result_from_row,
        )
        .optional()?)
}

fn latest_cell_results_in_mode(
    conn: &Connection,
    env_id: i64,
    mode: &str,
) -> Result<Vec<CellResult>> {
    let sql = format!(
        "SELECT {cols}
           FROM execution_contexts x CROSS JOIN cell_results c
           WHERE x.environment_id=?1 AND c.id=(
               SELECT r.id FROM cell_results r WHERE r.environment_id=x.environment_id
               AND r.agent_id=x.agent_id AND r.provider_id=x.provider_id
               AND r.purpose='matrix' AND r.cli_mode=?2 AND r.execution_context=x.context AND r.status!='cancelled'
               ORDER BY r.id DESC LIMIT 1)
          ORDER BY c.agent_id, c.provider_id",
        cols = CELL_COLUMNS
            .split(", ")
            .map(|c| format!("c.{}", c))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![env_id, mode], cell_result_from_row)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub fn get_setting(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row("SELECT value FROM settings WHERE key = ?1", [key], |row| {
            row.get(0)
        })
        .optional()?)
}

/// Upsert one settings key. This is intentionally generic: keys that are not
/// represented in `models::Settings` (for example auth secrets or future keys)
/// are preserved rather than being rewritten or dropped.
pub fn set_setting(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [key, value],
    )?;
    Ok(())
}

pub fn delete_setting(conn: &Connection, key: &str) -> Result<()> {
    conn.execute("DELETE FROM settings WHERE key = ?1", [key])?;
    Ok(())
}

fn settings_i64(
    values: &std::collections::HashMap<String, String>,
    key: &str,
    default: i64,
) -> i64 {
    values
        .get(key)
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(default)
}

fn settings_bool(
    values: &std::collections::HashMap<String, String>,
    key: &str,
    default: bool,
) -> bool {
    values
        .get(key)
        .and_then(|v| match v.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Some(true),
            "0" | "false" | "no" | "off" => Some(false),
            _ => None,
        })
        .unwrap_or(default)
}

fn settings_string(
    values: &std::collections::HashMap<String, String>,
    key: &str,
    default: &str,
) -> String {
    values
        .get(key)
        .cloned()
        .unwrap_or_else(|| default.to_string())
}

/// Load typed runner/site settings, using the §5 defaults for absent or invalid
/// numeric/boolean values. Unknown keys remain in the table untouched.
pub fn load_settings(conn: &Connection) -> Result<Settings> {
    let defaults = Settings::default();
    let mut stmt = conn.prepare("SELECT key, value FROM settings")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let values = rows.collect::<rusqlite::Result<std::collections::HashMap<_, _>>>()?;

    Ok(Settings {
        concurrency: settings_i64(&values, "concurrency", defaults.concurrency),
        default_scenarios: values
            .get("default_scenarios")
            .map(|v| Scenario::list_from_csv(v))
            .unwrap_or_else(|| defaults.default_scenarios.clone()),
        retry_on_error: settings_i64(&values, "retry_on_error", defaults.retry_on_error),
        retry_backoff_secs: settings_i64(
            &values,
            "retry_backoff_secs",
            defaults.retry_backoff_secs,
        ),
        daily_invocation_budget: settings_i64(
            &values,
            "daily_invocation_budget",
            defaults.daily_invocation_budget,
        ),
        paused: settings_bool(&values, "paused", defaults.paused),
        stale_after_days: settings_i64(&values, "stale_after_days", defaults.stale_after_days),
        keep_sandboxes: settings_string(&values, "keep_sandboxes", &defaults.keep_sandboxes),
        artifact_retention_days: settings_i64(
            &values,
            "artifact_retention_days",
            defaults.artifact_retention_days,
        ),
        min_free_disk_mb: settings_i64(&values, "min_free_disk_mb", defaults.min_free_disk_mb),
        public_base_url: settings_string(&values, "public_base_url", &defaults.public_base_url),
        default_public_env: settings_string(
            &values,
            "default_public_env",
            &defaults.default_public_env,
        ),
        public_show_models: settings_bool(
            &values,
            "public_show_models",
            defaults.public_show_models,
        ),
        display_utc_offset_minutes: settings_i64(
            &values,
            "display_utc_offset_minutes",
            defaults.display_utc_offset_minutes,
        ),
        embed_default_lang: settings_string(
            &values,
            "embed_default_lang",
            &defaults.embed_default_lang,
        ),
        embed_frame_ancestors: settings_string(
            &values,
            "embed_frame_ancestors",
            &defaults.embed_frame_ancestors,
        ),
        public_rate_limit_per_min: settings_i64(
            &values,
            "public_rate_limit_per_min",
            defaults.public_rate_limit_per_min,
        ),
        schedule: settings_string(&values, "schedule", &defaults.schedule),
        resource_sync_enabled: settings_bool(
            &values,
            "resource_sync_enabled",
            defaults.resource_sync_enabled,
        ),
        auto_run_on_version_change: settings_bool(
            &values,
            "auto_run_on_version_change",
            defaults.auto_run_on_version_change,
        ),
        version_check_interval_mins: settings_i64(
            &values,
            "version_check_interval_mins",
            defaults.version_check_interval_mins,
        ),
        webhook_url: settings_string(&values, "webhook_url", &defaults.webhook_url),
        contract_source_url: settings_string(
            &values,
            "contract_source_url",
            &defaults.contract_source_url,
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    fn env(slug: &str) -> Environment {
        Environment {
            id: 0,
            slug: slug.to_string(),
            name: format!("Env {slug}"),
            router_url: "https://router.example".to_string(),
            admin_email: "".to_string(),
            default_base_url: "https://api.example".to_string(),
            default_api_key: "env-key".to_string(),
            read_token: "read-token".to_string(),
            allow_inference: true,
            public: true,
            public_title: "环境".to_string(),
            public_title_en: "Environment".to_string(),
            revision: 0,
            notes: String::new(),
            sort_order: 0,
        }
    }

    fn agent(key: &str) -> Agent {
        Agent {
            id: 0,
            key: key.to_string(),
            name: format!("Agent {key}"),
            client_family: key.to_string(),
            router_agent_key: key.to_string(),
            protocol: Protocol::Chat,
            preset_key: None,
            binary_path: "/usr/local/bin/agent".to_string(),
            version_args: "--version".to_string(),
            args_template: "run {{prompt}}".to_string(),
            continue_template: String::new(),
            env_template: String::new(),
            files_template: String::new(),
            output_format: OutputFormat::GenericJson,
            timeout_secs: 180,
            use_tap: true,
            enabled: true,
            public: true,
            sort_order: 0,
            notes: String::new(),
            last_version: "1.0".to_string(),
            last_binary_sha256: "abc".to_string(),
            version_checked_at: Some(100),
        }
    }

    fn provider(key: &str) -> Provider {
        Provider {
            id: 0,
            key: key.to_string(),
            name: format!("Provider {key}"),
            name_en: format!("Provider {key}"),
            provider_type: format!("{key}_oauth"),
            family_id: format!("family.{key}_oauth"),
            icon: key.to_string(),
            enabled: true,
            public: true,
            sort_order: 0,
            notes: String::new(),
        }
    }

    fn target(provider_id: i64, environment_id: i64) -> Target {
        Target {
            id: 0,
            provider_id,
            environment_id,
            base_url: "https://share.example".to_string(),
            api_key: "target-key".to_string(),
            share_id: "share-1".to_string(),
            protocols: vec![Protocol::Chat, Protocol::Responses],
            model_messages: String::new(),
            model_responses: "resp-model".to_string(),
            model_chat: "chat-model".to_string(),
            model_generate_content: String::new(),
            min_interval_secs: 15,
            last_check_status: "ok".to_string(),
            last_check_at: Some(99),
            notes: String::new(),
            updated_at: 0,
        }
    }

    fn revision(conn: &Connection, env_id: i64) -> i64 {
        conn.query_row(
            "SELECT revision FROM environments WHERE id = ?1",
            [env_id],
            |row| row.get(0),
        )
        .unwrap()
    }

    #[test]
    fn slug_validation() {
        assert!(valid_slug("test"));
        assert!(valid_slug("a-0"));
        assert!(!valid_slug(""));
        assert!(!valid_slug("Test"));
        assert!(!valid_slug("under_score"));
        assert!(!valid_slug(&"a".repeat(33)));
    }

    #[test]
    fn environment_crud_and_revision() {
        let db = Db::open_memory().unwrap();
        db.with(|conn| {
            let id = insert_environment(conn, &env("test"), 10)?;
            let inserted = get_environment(conn, id)?.unwrap();
            assert_eq!(inserted.revision, 1);
            assert_eq!(inserted.default_api_key, "env-key");
            assert_eq!(get_environment_by_slug(conn, "test")?.unwrap().id, id);

            let mut changed = inserted.clone();
            changed.name = "Changed".to_string();
            changed.default_api_key = "must-be-ignored".to_string();
            changed.read_token = "must-be-ignored".to_string();
            assert!(update_environment(
                conn,
                &changed,
                KeyUpdate::Keep,
                KeyUpdate::Keep,
                20
            )?);
            let after = get_environment(conn, id)?.unwrap();
            assert_eq!(after.name, "Changed");
            assert_eq!(after.default_api_key, "env-key");
            assert_eq!(after.read_token, "read-token");
            assert_eq!(after.revision, 2);
            assert_eq!(list_environments(conn)?.len(), 1);

            assert!(delete_environment(conn, id)?);
            assert!(get_environment(conn, id)?.is_none());
            assert!(!delete_environment(conn, id)?);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn key_update_keep_set_clear_for_environment_and_target() {
        let db = Db::open_memory().unwrap();
        db.with(|conn| {
            let env_id = insert_environment(conn, &env("keys"), 1)?;
            let provider_id = insert_provider(conn, &provider("prov"), 1)?;
            let target_id = insert_target(conn, &target(provider_id, env_id), 1)?;

            let mut e = get_environment(conn, env_id)?.unwrap();
            assert!(update_environment(
                conn,
                &e,
                KeyUpdate::Set("new-env-key".to_string()),
                KeyUpdate::Clear,
                2
            )?);
            e = get_environment(conn, env_id)?.unwrap();
            assert_eq!(e.default_api_key, "new-env-key");
            assert_eq!(e.read_token, "");

            assert!(update_environment(
                conn,
                &e,
                KeyUpdate::Clear,
                KeyUpdate::Set("new-read-token".to_string()),
                3
            )?);
            let e = get_environment(conn, env_id)?.unwrap();
            assert_eq!(e.default_api_key, "");
            assert_eq!(e.read_token, "new-read-token");

            let mut t = get_target(conn, target_id)?.unwrap();
            t.api_key = "ignored".to_string();
            assert!(update_target(conn, &t, KeyUpdate::Keep, 2)?);
            assert_eq!(get_target(conn, target_id)?.unwrap().api_key, "target-key");
            assert!(update_target(
                conn,
                &t,
                KeyUpdate::Set("new-target-key".to_string()),
                3
            )?);
            assert_eq!(
                get_target(conn, target_id)?.unwrap().api_key,
                "new-target-key"
            );
            assert!(update_target(conn, &t, KeyUpdate::Clear, 4)?);
            assert_eq!(get_target(conn, target_id)?.unwrap().api_key, "");
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn agent_and_provider_writes_bump_every_environment() {
        let db = Db::open_memory().unwrap();
        db.with(|conn| {
            let env1 = insert_environment(conn, &env("one"), 1)?;
            let env2 = insert_environment(conn, &env("two"), 1)?;
            assert_eq!(revision(conn, env1), 1);
            assert_eq!(revision(conn, env2), 1);

            let agent_id = insert_agent(conn, &agent("agent-a"), 2)?;
            assert_eq!(revision(conn, env1), 2);
            assert_eq!(revision(conn, env2), 2);
            let mut a = get_agent(conn, agent_id)?.unwrap();
            a.name = "Renamed agent".to_string();
            assert!(update_agent(conn, &a, 3)?);
            assert_eq!(revision(conn, env1), 3);
            assert_eq!(revision(conn, env2), 3);

            let provider_id = insert_provider(conn, &provider("prov-a"), 4)?;
            assert_eq!(revision(conn, env1), 4);
            assert_eq!(revision(conn, env2), 4);
            let mut p = get_provider(conn, provider_id)?.unwrap();
            p.name = "Renamed provider".to_string();
            assert!(update_provider(conn, &p, 5)?);
            assert_eq!(revision(conn, env1), 5);
            assert_eq!(revision(conn, env2), 5);

            assert!(delete_provider(conn, provider_id)?);
            assert_eq!(revision(conn, env1), 6);
            assert_eq!(revision(conn, env2), 6);
            assert!(delete_agent(conn, agent_id)?);
            assert_eq!(revision(conn, env1), 7);
            assert_eq!(revision(conn, env2), 7);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn target_writes_bump_only_their_environments() {
        let db = Db::open_memory().unwrap();
        db.with(|conn| {
            let env1 = insert_environment(conn, &env("target-one"), 1)?;
            let env2 = insert_environment(conn, &env("target-two"), 1)?;
            let provider_id = insert_provider(conn, &provider("target-prov"), 1)?;
            let before1 = revision(conn, env1);
            let before2 = revision(conn, env2);

            let target_id = insert_target(conn, &target(provider_id, env1), 2)?;
            assert_eq!(revision(conn, env1), before1 + 1);
            assert_eq!(revision(conn, env2), before2);

            let mut t = get_target(conn, target_id)?.unwrap();
            t.notes = "changed".to_string();
            assert!(update_target(conn, &t, KeyUpdate::Keep, 3)?);
            assert_eq!(revision(conn, env1), before1 + 2);
            assert_eq!(revision(conn, env2), before2);

            t = get_target(conn, target_id)?.unwrap();
            t.environment_id = env2;
            assert!(update_target(conn, &t, KeyUpdate::Keep, 4)?);
            assert_eq!(revision(conn, env1), before1 + 3);
            assert_eq!(revision(conn, env2), before2 + 1);

            assert!(delete_target(conn, target_id)?);
            assert_eq!(revision(conn, env1), before1 + 3);
            assert_eq!(revision(conn, env2), before2 + 2);
            assert!(!delete_target(conn, target_id)?);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn write_and_revision_are_in_one_transaction() {
        let db = Db::open_memory().unwrap();
        db.with(|conn| {
            let env_id = insert_environment(conn, &env("atomic"), 1)?;
            conn.execute_batch(
                "CREATE TRIGGER fail_revision_bump
                 BEFORE UPDATE OF revision ON environments
                 BEGIN SELECT RAISE(ABORT, 'forced revision failure'); END;",
            )?;
            let mut e = get_environment(conn, env_id)?.unwrap();
            let original_revision = e.revision;
            e.name = "must roll back".to_string();
            let err = update_environment(conn, &e, KeyUpdate::Keep, KeyUpdate::Keep, 2);
            assert!(err.is_err());
            let after = get_environment(conn, env_id)?.unwrap();
            assert_eq!(after.name, "Env atomic");
            assert_eq!(after.revision, original_revision);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn latest_cell_results_picks_max_id_per_cell() {
        let db = Db::open_memory().unwrap();
        db.with(|conn| {
            let env_id = insert_environment(conn, &env("matrix"), 1)?;
            let agent1 = insert_agent(conn, &agent("a1"), 1)?;
            let agent2 = insert_agent(conn, &agent("a2"), 1)?;
            let provider1 = insert_provider(conn, &provider("p1"), 1)?;
            let provider2 = insert_provider(conn, &provider("p2"), 1)?;
            for pid in [provider1,provider2]{ insert_target(conn,&target(pid,env_id),1)?; }
            conn.execute(
                "INSERT INTO runs (id, environment_id, scope, scenarios, trigger, status, created_at)
                 VALUES (1, ?1, 'all', 'basic', 'manual', 'done', 1)",
                [env_id],
            )?;
            conn.execute(
                "INSERT INTO runs (id, environment_id, scope, scenarios, trigger, status, created_at)
                 VALUES (2, ?1, 'all', 'basic', 'manual', 'done', 2)",
                [env_id],
            )?;

            for (id, run_id, agent_id, provider_id, status, created_at) in [
                (1, 1, agent1, provider1, "fail", 10),
                (2, 1, agent1, provider1, "pass", 20),
                (3, 2, agent1, provider2, "partial", 30),
                (4, 2, agent2, provider1, "error", 40),
            ] {
                conn.execute(
                    "INSERT INTO cell_results (
                       id, run_id, environment_id, agent_id, provider_id, status,
                       reconcile_status, created_at
                     ) VALUES (?1,?2,?3,?4,?5,?6,'matched',?7)",
                    params![id, run_id, env_id, agent_id, provider_id, status, created_at],
                )?;
            }

            let latest = latest_cell_results(conn, env_id)?;
            assert_eq!(latest.len(), 3);
            let a1p1 = latest
                .iter()
                .find(|c| c.agent_id == agent1 && c.provider_id == provider1)
                .unwrap();
            assert_eq!(a1p1.id, 2);
            assert_eq!(a1p1.status, CellStatus::Pass);
            assert_eq!(a1p1.reconcile_status, Some(ReconcileStatus::Matched));
            assert_eq!(conclusions(conn,env_id)?.len(),4);
            conn.execute("UPDATE targets SET share_id='replacement' WHERE provider_id=?1",[provider1])?;
            assert_eq!(conclusions(conn,env_id)?.len(),1);
            assert!(cell_result_in_mode(conn,env_id,agent1,provider1,"default",None)?.is_none());
            assert!(cell_result_in_mode(conn,env_id,agent1,provider1,"default",Some(1))?.is_some());
            assert!(latest
                .iter()
                .any(|c| c.agent_id == agent1 && c.provider_id == provider2 && c.id == 3));
            assert!(latest
                .iter()
                .any(|c| c.agent_id == agent2 && c.provider_id == provider1 && c.id == 4));
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn settings_roundtrip_and_unknown_keys_survive() {
        let db = Db::open_memory().unwrap();
        db.with(|conn| {
            assert_eq!(get_setting(conn, "missing")?, None);
            let defaults = load_settings(conn)?;
            assert_eq!(defaults.concurrency, 2);
            assert_eq!(defaults.default_scenarios, Scenario::ALL.to_vec());
            assert!(defaults.paused, "manual-only is the safe product default");

            set_setting(conn, "concurrency", "7")?;
            set_setting(conn, "default_scenarios", "basic,multi_turn")?;
            set_setting(conn, "paused", "true")?;
            set_setting(conn, "stale_after_days", "45")?;
            set_setting(conn, "keep_sandboxes", "all")?;
            set_setting(conn, "public_show_models", "1")?;
            set_setting(conn, "display_utc_offset_minutes", "0")?;
            set_setting(conn, "embed_default_lang", "en")?;
            set_setting(conn, "schedule", "daily@03:30")?;
            set_setting(conn, "auto_run_on_version_change", "yes")?;
            set_setting(conn, "version_check_interval_mins", "15")?;
            set_setting(conn, "webhook_url", "https://hook.example")?;
            set_setting(conn, "contract_source_url", "https://contract.example")?;
            set_setting(conn, "admin_password_hash", "secret-hash")?;

            let loaded = load_settings(conn)?;
            assert_eq!(loaded.concurrency, 7);
            assert_eq!(
                loaded.default_scenarios,
                vec![Scenario::Basic, Scenario::MultiTurn]
            );
            assert!(loaded.paused);
            assert_eq!(loaded.stale_after_days, 45);
            assert_eq!(loaded.keep_sandboxes, "all");
            assert!(loaded.public_show_models);
            assert_eq!(loaded.display_utc_offset_minutes, 0);
            assert_eq!(loaded.embed_default_lang, "en");
            assert_eq!(loaded.schedule, "daily@03:30");
            assert!(loaded.auto_run_on_version_change);
            assert_eq!(loaded.version_check_interval_mins, 15);
            assert_eq!(loaded.webhook_url, "https://hook.example");
            assert_eq!(loaded.contract_source_url, "https://contract.example");
            assert_eq!(
                get_setting(conn, "admin_password_hash")?,
                Some("secret-hash".to_string())
            );
            delete_setting(conn, "admin_password_hash")?;
            assert_eq!(get_setting(conn, "admin_password_hash")?, None);

            set_setting(conn, "concurrency", "not-a-number")?;
            assert_eq!(load_settings(conn)?.concurrency, 2);
            assert_eq!(
                get_setting(conn, "concurrency")?,
                Some("not-a-number".to_string())
            );
            Ok(())
        })
        .unwrap();
    }
}
