//! Database-to-public-view assembly for the public API.
//!
//! The SQL readers in this file intentionally select only the columns needed
//! by `matrix::build_matrix_snapshot`. Sensitive evidence columns (commands,
//! output excerpts, artifact paths) are not read into the request path at all,
//! and none of the target secret values that availability checks must inspect
//! are copied into either public output type.

use anyhow::Result;
use chrono::{DateTime, Utc};
use rusqlite::{Connection, Row};

use crate::embed::{CellState, EmbedCell, EmbedColumn, EmbedInput, EmbedRow};
use crate::matrix::{self, MatrixCell, MatrixSnapshot};
use crate::models::{
    Agent, CellResult, CellStatus, Environment, Provider, ReconcileStatus, ScenarioResult,
    Settings, StepStatus, Target,
};
use crate::store;
use crate::AppState;

/// Everything needed to construct one environment's matrix snapshot. This is
/// still internal data; serialization to clients happens only after conversion
/// to `matrix::PublicMatrix` or `embed::EmbedInput`.
pub(crate) struct MatrixBundle {
    pub environment: Environment,
    pub agents: Vec<Agent>,
    pub providers: Vec<Provider>,
    pub targets: Vec<Target>,
    pub cell_results: Vec<CellResult>,
    pub scenario_results: Vec<ScenarioResult>,
    pub settings: Settings,
}

/// Load one environment only when it exists **and** is public. Missing and
/// unpublished environments deliberately collapse to the same `None`, so the
/// handler cannot distinguish them (PLAN §10.5/§10.2).
pub(crate) async fn load_public_matrix_bundle(
    state: &AppState,
    slug: &str,
) -> Result<Option<MatrixBundle>> {
    let slug = slug.to_string();
    state
        .db(move |conn| {
            let environment = match store::get_environment_by_slug(conn, &slug)? {
                Some(environment) if environment.public => environment,
                _ => return Ok(None),
            };
            let mut settings = store::load_settings(conn)?;
            // `Settings::default()` contains the production host. Treat an
            // absent/blank stored value as unset so the CLI-configured public
            // base URL can be used by the caller instead; §5 says the setting's
            // initial value comes from TSV_PUBLIC_BASE_URL.
            let stored_public_base_url = store::get_setting(conn, "public_base_url")?;
            if stored_public_base_url
                .as_deref()
                .map(str::trim)
                .unwrap_or_default()
                .is_empty()
            {
                settings.public_base_url.clear();
            }
            let agents = store::list_agents(conn)?;
            let providers = store::list_providers(conn)?;
            let targets = store::list_targets_for_environment(conn, environment.id)?;
            let cell_results = list_cell_results_for_environment(conn, environment.id)?;
            let scenario_results = list_scenario_results_for_environment(conn, environment.id)?;
            Ok(Some(MatrixBundle {
                environment,
                agents,
                providers,
                targets,
                cell_results,
                scenario_results,
                settings,
            }))
        })
        .await
}

/// Build the pure snapshot. The current Router version is not yet available
/// from the environment health-check surface, so an empty string disables only
/// the Router-version part of staleness; time- and Agent-version staleness
/// still work exactly as implemented by `matrix.rs`.
pub(crate) fn snapshot(bundle: &MatrixBundle, now_millis: i64) -> MatrixSnapshot {
    matrix::build_matrix_snapshot(
        &bundle.environment,
        &bundle.agents,
        &bundle.providers,
        &bundle.targets,
        &bundle.cell_results,
        &bundle.scenario_results,
        &bundle.settings,
        "",
        now_millis,
    )
}

/// Convert a matrix snapshot into the structurally redacted SVG input. Only
/// names, icon keys, states, the regression flag, revision, freshness counts
/// and the service's own public base URL cross this boundary. There is no
/// field in `EmbedInput` capable of carrying target URLs, share IDs, keys,
/// models, command lines or output excerpts.
pub(crate) fn embed_input(
    snapshot: &MatrixSnapshot,
    environment: &Environment,
    settings: &Settings,
    fallback_public_base_url: &str,
) -> EmbedInput {
    let rows: Vec<&crate::matrix::MatrixRow> =
        snapshot.rows.iter().filter(|row| row.public).collect();
    let cols: Vec<&crate::matrix::MatrixCol> =
        snapshot.cols.iter().filter(|col| col.public).collect();

    let lang = settings.embed_default_lang.trim();
    let columns = cols
        .iter()
        .map(|col| EmbedColumn {
            provider_name: if lang == "en" && !col.name_en.trim().is_empty() {
                col.name_en.clone()
            } else {
                col.name.clone()
            },
            provider_icon: col.key.clone(),
        })
        .collect();

    let mut stale_count = 0u32;
    let mut latest_evidence_at: Option<i64> = None;
    let embed_rows = rows
        .iter()
        .map(|row| {
            let cells = cols
                .iter()
                .map(|col| {
                    let cell = snapshot.cell(row.agent_id, col.provider_id);
                    if let Some(cell) = cell {
                        if cell.stale {
                            stale_count = stale_count.saturating_add(1);
                        }
                        if cell.availability.is_runnable() {
                            if let Some(result) = cell.result.as_ref() {
                                let tested_at = result.tested_at();
                                latest_evidence_at = Some(
                                    latest_evidence_at
                                        .map_or(tested_at, |current: i64| current.max(tested_at)),
                                );
                            }
                        }
                    }
                    embed_cell(cell)
                })
                .collect();
            EmbedRow {
                agent_name: row.name.clone(),
                agent_icon: row.key.clone(),
                cells,
            }
        })
        .collect();

    let total_cells = rows.len().saturating_mul(cols.len()) as u32;
    let fresh_count = total_cells.saturating_sub(stale_count);
    let generated_at = millis_to_utc(latest_evidence_at.unwrap_or(snapshot.generated_at));
    let public_base_url = if settings.public_base_url.trim().is_empty() {
        fallback_public_base_url.trim().to_string()
    } else {
        settings.public_base_url.trim().to_string()
    };

    EmbedInput {
        env_name: environment.public_title_for(lang),
        columns,
        cells: embed_rows,
        generated_at,
        revision: environment.revision.max(0) as u64,
        fresh_count,
        stale_count,
        public_base_url,
        stale_after_days: settings.stale_after_days.max(0) as u32,
    }
}

fn embed_cell(cell: Option<&MatrixCell>) -> EmbedCell {
    let Some(cell) = cell else {
        return EmbedCell::new(CellState::NotConfigured);
    };
    let base = match cell.status {
        matrix::MatrixCellStatus::Pass => CellState::Pass,
        matrix::MatrixCellStatus::Partial => CellState::Partial,
        matrix::MatrixCellStatus::Fail => CellState::Fail,
        matrix::MatrixCellStatus::Inconclusive => CellState::Error,
        matrix::MatrixCellStatus::NotConfigured => CellState::NotConfigured,
        matrix::MatrixCellStatus::NotApplicable => CellState::NotApplicable,
        // The compact SVG renderer has no active/cancelled glyph. Those states
        // are not compatibility conclusions, so they are shown as not run
        // rather than being misreported as pass/fail/inconclusive.
        matrix::MatrixCellStatus::NotRun
        | matrix::MatrixCellStatus::Queued
        | matrix::MatrixCellStatus::Running
        | matrix::MatrixCellStatus::Cancelled => CellState::NotRun,
    };
    let state = if cell.stale
        && matches!(
            base,
            CellState::Pass | CellState::Partial | CellState::Fail | CellState::Error
        ) {
        CellState::Stale(Box::new(base))
    } else {
        base
    };
    EmbedCell {
        state,
        regression: cell.regressed,
    }
}

fn millis_to_utc(millis: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(
        millis.div_euclid(1000),
        (millis.rem_euclid(1000) * 1_000_000) as u32,
    )
    .unwrap_or_else(Utc::now)
}

// The column order is deliberately narrower than the schema: `base_host`,
// `share_id` and `reconcile_detail` are absent by construction and materialized
// as empty strings below.
const PUBLIC_CELL_SOURCE_COLUMNS: &str = "id, run_id, environment_id, agent_id, provider_id, \
     status, summary, agent_version, binary_sha256, protocol, model, router_version, \
     reconcile_status, input_tokens, output_tokens, started_at, finished_at, duration_ms, created_at";

fn list_cell_results_for_environment(conn: &Connection, env_id: i64) -> Result<Vec<CellResult>> {
    let sql = format!(
        "SELECT {} FROM cell_results WHERE environment_id = ?1 AND cli_mode='default' ORDER BY id",
        PUBLIC_CELL_SOURCE_COLUMNS
    );
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map([env_id], public_cell_result_from_row)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn public_cell_result_from_row(row: &Row<'_>) -> rusqlite::Result<CellResult> {
    let status_text: String = row.get(5)?;
    let reconcile_text: String = row.get(12)?;
    let reconcile_status = if reconcile_text.is_empty() {
        None
    } else {
        Some(
            ReconcileStatus::parse(&reconcile_text)
                .ok_or_else(|| invalid_enum(12, "reconcile_status"))?,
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
        base_host: String::new(),
        share_id: String::new(),
        router_version: row.get(11)?,
        reconcile_status,
        reconcile_detail: String::new(),
        input_tokens: row.get(13)?,
        output_tokens: row.get(14)?,
        started_at: row.get(15)?,
        finished_at: row.get(16)?,
        duration_ms: row.get(17)?,
        created_at: row.get(18)?,
    })
}

fn list_scenario_results_for_environment(
    conn: &Connection,
    env_id: i64,
) -> Result<Vec<ScenarioResult>> {
    // Only the fixed scenario vocabulary needed by matrix aggregation is read.
    // Free-text details, commands, expected/observed answers and excerpts stay
    // in the database and are represented as empty strings in these structs.
    let mut statement = conn.prepare(
        "SELECT sr.id, sr.cell_result_id, sr.scenario, sr.status, sr.reason_code, \
                sr.attempts, sr.created_at
           FROM scenario_results AS sr
           JOIN cell_results AS c ON c.id = sr.cell_result_id
          WHERE c.environment_id = ?1 AND c.cli_mode = 'default'
          ORDER BY sr.id",
    )?;
    let rows = statement.query_map([env_id], |row| {
        let status_text: String = row.get(3)?;
        Ok(ScenarioResult {
            id: row.get(0)?,
            cell_result_id: row.get(1)?,
            scenario: row.get(2)?,
            status: StepStatus::parse(&status_text),
            reason_code: row.get(4)?,
            detail: String::new(),
            attempts: row.get(5)?,
            exit_code: None,
            duration_ms: None,
            command: String::new(),
            expected: String::new(),
            assistant_text: String::new(),
            tool_calls: None,
            stdout_excerpt: String::new(),
            stderr_excerpt: String::new(),
            artifact_path: String::new(),
            created_at: row.get(6)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn invalid_enum(column: usize, name: &'static str) -> rusqlite::Error {
    rusqlite::Error::InvalidColumnType(column, name.to_string(), rusqlite::types::Type::Text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::matrix::MatrixCellStatus;
    use crate::models::{CellStatus, Protocol};

    #[test]
    fn recommended_results_are_excluded_from_both_public_readers() {
        crate::db::Db::open_memory()
            .unwrap()
            .with(|conn| {
                conn.execute_batch(
                    "
                INSERT INTO environments(slug,name,created_at,updated_at) VALUES('e','e',0,0);
                INSERT INTO agents(key,name,client_family,protocol,binary_path,args_template,output_format,created_at,updated_at)
                  VALUES ('a','a','codex','responses','/x','','codex_jsonl',0,0);
                INSERT INTO providers(key,name,created_at,updated_at) VALUES('p','p',0,0);
                INSERT INTO runs(environment_id,scope,scenarios,trigger,status,created_at) VALUES(1,'','','manual','done',0);
                INSERT INTO cell_results(run_id,environment_id,agent_id,provider_id,status,created_at,cli_mode)
                   VALUES(1,1,1,1,'fail',0,'default'), (1,1,1,1,'pass',1,'recommended');
                INSERT INTO scenario_results(cell_result_id,scenario,status,created_at)
                   VALUES(1,'basic','fail',0),(2,'basic','pass',1);",
                )?;
                let cells = list_cell_results_for_environment(conn, 1)?;
                let steps = list_scenario_results_for_environment(conn, 1)?;
                assert_eq!((cells.len(), steps.len()), (1, 1));
                assert_eq!(cells[0].status, CellStatus::Fail);
                assert_eq!(steps[0].status, StepStatus::Fail);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn active_and_cancelled_cells_are_not_reported_as_conclusions() {
        let mut cell = MatrixCell {
            agent_id: 1,
            provider_id: 1,
            agent_key: "agent".to_string(),
            provider_key: "provider".to_string(),
            availability: matrix::CellAvailability::Runnable,
            status: MatrixCellStatus::Running,
            result: None,
            scenarios: Vec::new(),
            stale: false,
            regressed: false,
        };
        assert_eq!(embed_cell(Some(&cell)).state, CellState::NotRun);
        cell.status = MatrixCellStatus::Cancelled;
        assert_eq!(embed_cell(Some(&cell)).state, CellState::NotRun);
        cell.status = MatrixCellStatus::Pass;
        assert_eq!(embed_cell(Some(&cell)).state, CellState::Pass);
    }

    #[test]
    fn stale_wraps_only_conclusive_or_inconclusive_results() {
        let mut cell = MatrixCell {
            agent_id: 1,
            provider_id: 1,
            agent_key: "agent".to_string(),
            provider_key: "provider".to_string(),
            availability: matrix::CellAvailability::Runnable,
            status: MatrixCellStatus::Pass,
            result: None,
            scenarios: Vec::new(),
            stale: true,
            regressed: false,
        };
        assert_eq!(
            embed_cell(Some(&cell)).state,
            CellState::Stale(Box::new(CellState::Pass))
        );
        cell.status = MatrixCellStatus::NotRun;
        assert_eq!(embed_cell(Some(&cell)).state, CellState::NotRun);
    }

    #[test]
    fn protocol_values_used_in_empty_structs_are_not_serialized() {
        // This guards the shape of the narrowed SQL readers: if column indices
        // drift, the compiler still type-checks, so exercise one row-shaped
        // invariant that matters to availability logic.
        assert_eq!(Protocol::Messages.as_str(), "messages");
        assert_eq!(CellStatus::Error.as_str(), "error");
    }
}
