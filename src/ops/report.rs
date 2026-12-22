use super::*;
use axum::{
    extract::Query,
    response::sse::{Event, Sse},
};
use rusqlite::types::ValueRef;
use std::{
    io::{Cursor, Write},
    time::{Duration, Instant},
};

fn rows(c: &Connection, sql: &str, key: impl rusqlite::ToSql) -> Result<Vec<Value>> {
    let mut stmt = c.prepare(sql)?;
    let names = stmt
        .column_names()
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let mut result = vec![];
    let mut rows = stmt.query([key])?;
    while let Some(r) = rows.next()? {
        let mut v = json!({});
        for (i, k) in names.iter().enumerate() {
            v[k] = match r.get_ref(i)? {
                ValueRef::Integer(n) => json!(n),
                ValueRef::Text(b) => json!(std::str::from_utf8(b)?),
                _ => Value::Null,
            };
        }
        result.push(v);
    }
    Ok(result)
}
fn summary(c: &Connection, id: &str) -> Result<Value> {
    let mut info=rows(c,"SELECT j.id job_id,j.receipt_match,j.principal,j.source replay_of,j.run_id,j.state,
 j.reason,j.version report_version,j.reserved,j.created,j.updated,c.status verdict,c.reconcile_status,
 c.reconcile_attempts,c.duration_ms,c.input_tokens,c.output_tokens,
 json_array_length(j.request,'$.scenarios') requested_scenarios,
 (SELECT count(*) FROM scenario_results s WHERE s.cell_result_id=c.id AND s.status!='running') finished_scenarios,
 (SELECT count(*) FROM ops_turns t JOIN ops_attempts a ON t.attempt=a.id JOIN scenario_results s ON s.id=a.scenario_id WHERE s.cell_result_id=c.id AND json_extract(t.evidence,'$.stage')='finished') completed_turns,
 (SELECT coalesce(sum(CASE WHEN s.scenario='multi_turn' THEN 2 ELSE 1 END),0) FROM ops_attempts a JOIN scenario_results s ON s.id=a.scenario_id WHERE s.cell_result_id=c.id) debited
 FROM ops_jobs j LEFT JOIN cell_results c ON c.run_id=j.run_id WHERE j.id=?1",id)?.pop().context("job")?;
    if let Some(run) = info["run_id"].as_i64() {
        info["scenario_progress"] = Value::Array(rows(c,
            "SELECT s.scenario AS name, s.status, s.attempts,
             (SELECT a.verdict FROM ops_attempts a WHERE a.scenario_id=s.id ORDER BY a.rowid DESC LIMIT 1) AS last_attempt
             FROM scenario_results s JOIN cell_results c ON c.id=s.cell_result_id WHERE c.run_id=?1 ORDER BY s.id",
            run)?);
    }
    info["schema_version"] = json!(1);
    info["report"] = json!(format!("/api/ops/v1/jobs/{id}/report"));
    Ok(info)
}
fn build(c: &Connection, id: &str, request: Submit) -> Result<Value> {
    let mut v = summary(c, id)?;
    v["request"] = json!(request);
    let raw: Option<String> =
        c.query_row("SELECT snapshot FROM ops_jobs WHERE id=?1", [id], |r| {
            r.get(0)
        })?;
    if let Some(raw) = raw {
        let snap: Value = serde_json::from_str(&raw)?;
        v.as_object_mut()
            .unwrap()
            .extend(snap.as_object().context("snapshot")?.clone());
    }
    let run = v["run_id"].as_i64().unwrap_or(-1);
    let mut scenarios=rows(c,"SELECT s.id,s.scenario name,s.status verdict,s.reason_code reason,s.expected,s.created_at,s.finished_at,s.router_http_status,s.process_count FROM scenario_results s JOIN cell_results c ON c.id=s.cell_result_id WHERE c.run_id=?1 ORDER BY s.id",run)?;
    let mut gaps = std::collections::BTreeSet::new();
    let mut hints = vec![];
    let mut exact = 0;
    for s in &mut scenarios {
        let mut attempts=rows(c,"SELECT id,started,finished,verdict,reason,continuation FROM ops_attempts WHERE scenario_id=?1 ORDER BY rowid",s["id"].as_i64().unwrap())?;
        if attempts.is_empty() {
            gaps.insert("scenario_not_started");
        }
        for (i, a) in attempts.iter_mut().enumerate() {
            a["number"] = json!(i + 1);
            let mut turns = rows(
                c,
                "SELECT id,evidence FROM ops_turns WHERE attempt=?1 ORDER BY turn",
                a["id"].as_str().unwrap(),
            )?;
            if a["finished"].is_null() {
                gaps.insert("attempt_incomplete");
            }
            for t in &mut turns {
                let key = t["id"].as_str().unwrap().to_string();
                *t = serde_json::from_str(t["evidence"].as_str().context("turn")?)?;
                t["id"] = json!(key);
                let http = rows(
                    c,
                    "SELECT method,path,status,request_model,request_id,ingress_id,error_code,
                    retry_after,ttfb_ms,duration_ms,stream_completed,is_stream,req_bytes,resp_bytes,
                    started_at,receipt_status FROM http_exchanges WHERE turn_id=?1 ORDER BY seq",
                    &key,
                )?;
                if t["capture"] == "unavailable_remote" {
                    gaps.insert("remote_http_not_captured");
                }
                if t["stage"] == "starting" {
                    gaps.insert("turn_outcome_missing");
                }
                if t["stdout"]["state"] == "unavailable" || t["stderr"]["state"] == "unavailable" {
                    gaps.insert("non_text_output");
                }
                if http.is_empty() {
                    gaps.insert("http_not_observed");
                }
                for h in &http {
                    if !h["receipt_status"].is_null() {
                        exact += 1;
                    }
                    if let Some(code) = h["status"].as_i64().filter(|c| *c >= 400) {
                        hints.push(json!({"basis":"http","status":code,"turn_id":key,"check":match code{429=>"retry_after_and_quota",401|403=>"share_access_and_credential",400|404|422=>"protocol_and_model",_=>"router_and_upstream_availability"}}));
                    }
                }
                t["http"] = json!(http);
                for stream in rows(
                    c,
                    "SELECT stream,expires FROM ops_artifacts WHERE turn_id=?1",
                    &key,
                )? {
                    let name = stream["stream"].as_str().unwrap();
                    if stream["expires"].as_i64().unwrap() <= now() {
                        t[name]["state"] = json!("expired");
                        gaps.insert("artifact_expired");
                    }
                    t[name]["expires"] = stream["expires"].clone();
                    if t[name]["truncated"] == true {
                        gaps.insert("truncated");
                    }
                }
            }
            a["turns"] = json!(turns);
        }
        s["attempts"] = json!(attempts);
        if s["verdict"] != "pass" && s["verdict"] != "running" {
            let reason = s["reason"].as_str().unwrap_or("");
            let check = match reason {
                "rate_limited" => "check_quota_and_retry_after",
                "spawn_failed" => "verify_version_and_executable",
                "timeout" | "upstream_unavailable" => "check_network_and_service",
                "interrupted" => "verify_permissions_and_configuration",
                "lease_denied" => "verify_router_delegation_and_user_scope",
                _ => "compare_parser_events_and_expected_output",
            };
            hints.push(
                json!({"basis":"cli_or_judge","reason":reason,"scenario":s["name"],"check":check}),
            );
        }
    }
    if v["reason"] == "binary_changed" {
        hints.push(json!({"basis":"version_probe","check":"verify_binary_and_rescan"}));
    }
    if run < 0 {
        gaps.insert("no_run");
    }
    if exact == 0 {
        gaps.insert("no_exact_http_receipt");
    }
    let state = match v["reconcile_status"].as_str() {
        Some("") if v["target"]["reconciliation_configured"] == true => "pending",
        Some("") | None => "unavailable",
        Some(status) => status,
    };
    v["reconciliation"] =
        json!({"state":state,"exact_http_receipts":exact,"match":v["receipt_match"]});
    v["timeline"] = json!(rows(
        c,
        "SELECT version,state,at FROM ops_events WHERE job_id=?1 ORDER BY version",
        id
    )?);
    v["scenarios"] = json!(scenarios);
    v["evidence_gaps"] = json!(gaps);
    v["suggestions"] = json!(hints);
    Ok(v)
}
fn terminal(v: &Value) -> bool {
    matches!(
        v["state"].as_str(),
        Some("completed" | "cancelled" | "rejected" | "interrupted")
    )
}
#[derive(Deserialize, Default)]
pub(super) struct Wait {
    #[serde(default)]
    wait_seconds: u64,
}
async fn poll(
    app: &Arc<AppState>,
    g: &Grant,
    id: &str,
    session: &Option<Extension<crate::web::SessionToken>>,
) -> Result<Option<Value>> {
    if let Some(Extension(crate::web::SessionToken(key))) = session {
        if !console::live(app, key, g).await {
            return Ok(None);
        }
    }
    let id = id.to_string();
    let owner = g.clone();
    app.db(move |c| {
        if !grant(&owner.sha256).is_some_and(|v| {
            v.principal == owner.principal && owned(c, &v, &id, "read").ok().flatten().is_some()
        }) {
            return Ok(None);
        }
        Ok(Some(summary(c, &id)?))
    })
    .await
}
pub(super) async fn status(
    State(app): State<Arc<AppState>>,
    Extension(g): Extension<Grant>,
    session: Option<Extension<crate::web::SessionToken>>,
    Path(id): Path<String>,
    Query(w): Query<Wait>,
) -> Response {
    let start = Instant::now();
    loop {
        match poll(&app, &g, &id, &session).await {
            Ok(Some(v))
                if terminal(&v)
                    || start.elapsed().as_secs() >= w.wait_seconds.min(20)
                    || app.shutdown.is_cancelled() =>
            {
                return Json(v).into_response()
            }
            Ok(Some(_)) => tokio::time::sleep(Duration::from_millis(250)).await,
            Ok(None) => return error(404, "job"),
            Err(e) => return internal(e),
        }
    }
}
pub(super) async fn events(
    State(app): State<Arc<AppState>>,
    Extension(g): Extension<Grant>,
    session: Option<Extension<crate::web::SessionToken>>,
    Path(id): Path<String>,
) -> Response {
    if !matches!(poll(&app, &g, &id, &session).await, Ok(Some(_))) {
        return error(404, "job");
    }
    Sse::new(futures_util::stream::unfold(
        (app, g, id, 0, session),
        |(app, g, id, n, session)| async move {
            if n >= 20 || app.shutdown.is_cancelled() {
                return None;
            }
            if n > 0 {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            let v = poll(&app, &g, &id, &session).await.ok()??;
            let next = if terminal(&v) { 20 } else { n + 1 };
            Some((
                Ok::<_, std::convert::Infallible>(Event::default().data(v.to_string())),
                (app, g, id, next, session),
            ))
        },
    ))
    .into_response()
}
pub(super) async fn report(
    State(app): State<Arc<AppState>>,
    Extension(g): Extension<Grant>,
    Path(id): Path<String>,
) -> Response {
    app.db(move |c| match owned(c, &g, &id, "read")? {
        Some(r) => Ok(Json(build(c, &id, r)?).into_response()),
        None => Ok(error(404, "job")),
    })
    .await
    .unwrap_or_else(internal)
}
pub(super) async fn history(
    State(app): State<Arc<AppState>>,
    Extension(g): Extension<Grant>,
    Path(run): Path<i64>,
) -> Response {
    app.db(move |c| {
        let job = c
            .query_row("SELECT id FROM ops_jobs WHERE run_id=?1", [run], |r| {
                r.get::<_, String>(0)
            })
            .optional()?;
        if let Some(id) = job {
            return match owned(c, &g, &id, "read")? {
                Some(r) => Ok(Json(build(c, &id, r)?).into_response()),
                None => Ok(error(404, "job")),
            };
        }
        if !g.has("history") || !g.has("read") {
            return Ok(error(404, "job"));
        }
        let cells = rows(
            c,
            "SELECT c.id,c.run_id,e.slug environment,a.key agent,p.key provider,c.share_id,
                    c.agent_version,c.binary_sha256,c.protocol,c.model,c.status verdict,
                    c.started_at,c.finished_at,c.cli_mode
             FROM cell_results c JOIN environments e ON c.environment_id=e.id
             JOIN agents a ON a.id=c.agent_id JOIN providers p ON p.id=c.provider_id
             WHERE c.run_id=?1 AND c.purpose='matrix'",
            run,
        )?;
        let Some(v) = cells.into_iter().find(|v| {
            g.cells.iter().any(|[e, a, p, s]| {
                v["environment"] == *e
                    && v["agent"] == *a
                    && v["provider"] == *p
                    && v["share_id"] == *s
            })
        }) else {
            return Ok(error(404, "job"));
        };
        let scenarios = rows(
            c,
            "SELECT scenario,status,attempts,reason_code,duration_ms FROM scenario_results
             WHERE cell_result_id=?1",
            v["id"].as_i64().context("cell")?,
        )?;
        Ok(Json(
            json!({"schema_version":1,"historical":v,"scenarios":scenarios,
            "evidence_gaps":["no_execution_snapshot","no_turn_index"]}),
        )
        .into_response())
    })
    .await
    .unwrap_or_else(internal)
}

pub(super) async fn compare(
    State(app): State<Arc<AppState>>,
    Extension(g): Extension<Grant>,
    Path((id, other)): Path<(String, String)>,
) -> Response {
    app.db(move |c| {
        let (Some(a), Some(b)) = (owned(c, &g, &id, "read")?, owned(c, &g, &other, "read")?) else {
            return Ok(error(404, "job"));
        };
        let (a, b) = (build(c, &id, a)?, build(c, &other, b)?);
        let mut changes = vec![];
        for path in [
            "/request/environment",
            "/request/agent",
            "/request/provider",
            "/request/scenarios",
            "/request/mode",
            "/agent/version",
            "/agent/binary_sha256",
            "/agent/machine_ref",
            "/agent/template_sha256",
            "/target/share_id",
            "/target/configured_model",
            "/target/protocol",
            "/target/credential/ref",
            "/target/credential/temporary",
            "/target/revision",
            "/judgement_version",
            "/verdict",
            "/reconciliation/state",
        ] {
            if a.pointer(path) != b.pointer(path) {
                changes
                    .push(json!({"field":path,"before":a.pointer(path),"after":b.pointer(path)}));
            }
        }
        Ok(Json(json!({"before":id,"after":other,"changes":changes,
            "scenarios":[a["scenarios"],b["scenarios"]]}))
        .into_response())
    })
    .await
    .unwrap_or_else(internal)
}
const ART: &str = " FROM ops_artifacts f JOIN ops_turns t ON t.id=f.turn_id
   JOIN ops_attempts a ON a.id=t.attempt JOIN scenario_results s ON s.id=a.scenario_id
   JOIN cell_results c ON c.id=s.cell_result_id JOIN ops_jobs j ON j.run_id=c.run_id WHERE j.id=?1";
#[derive(Deserialize)]
pub(super) struct Page {
    #[serde(default)]
    offset: i64,
    limit: Option<i64>,
}
fn download(data: Vec<u8>, mime: &'static str) -> Response {
    (
        [
            ("content-type", mime),
            ("content-disposition", "attachment"),
        ],
        data,
    )
        .into_response()
}
pub(super) async fn artifact(
    State(app): State<Arc<AppState>>,
    Extension(g): Extension<Grant>,
    Path((id, aid)): Path<(String, String)>,
    Query(q): Query<Page>,
) -> Response {
    app.db(move |c| {
        if owned(c, &g, &id, "artifacts")?.is_none() {
            return Ok(error(404, "job"));
        }
        let sql = format!(
            "SELECT CASE WHEN f.expires>?3 THEN substr(f.content,?4,?5) END {ART} AND f.id=?2"
        );
        let data = c
            .query_row(
                &sql,
                params![
                    id,
                    aid,
                    now(),
                    q.offset.max(0).saturating_add(1),
                    q.limit.unwrap_or(262144).clamp(1, 1048576)
                ],
                |r| r.get::<_, Option<Vec<u8>>>(0),
            )
            .optional()?;
        Ok(match data {
            None => error(404, "artifact"),
            Some(None) => error(410, "expired"),
            Some(Some(b)) => download(b, "application/octet-stream"),
        })
    })
    .await
    .unwrap_or_else(internal)
}
pub(super) async fn bundle(
    State(app): State<Arc<AppState>>,
    Extension(g): Extension<Grant>,
    Path(id): Path<String>,
) -> Response {
    app.db(move |c| {
        let Some(r) = owned(c, &g, &id, "read")?.filter(|_| g.has("artifacts")) else {
            return Ok(error(404, "job"));
        };
        let mut z = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        z.start_file("report.json", opts)?;
        z.write_all(&serde_json::to_vec_pretty(&build(c, &id, r)?)?)?;
        let mut stmt = c.prepare(&format!(
            "SELECT f.id,f.content {ART} AND f.expires>?2 AND f.content IS NOT NULL"
        ))?;
        let mut items = stmt.query(params![id, now()])?;
        let mut bytes = 0;
        while let Some(row) = items.next()? {
            let key = uuid::Uuid::parse_str(&row.get::<_, String>(0)?)?;
            let data: Vec<u8> = row.get(1)?;
            bytes += data.len();
            if bytes > 32 * 1024 * 1024 {
                return Ok(error(413, "use_artifact_pages"));
            }
            z.start_file(format!("artifacts/{key}.txt"), opts)?;
            z.write_all(&data)?;
        }
        Ok(download(z.finish()?.into_inner(), "application/zip"))
    })
    .await
    .unwrap_or_else(internal)
}
