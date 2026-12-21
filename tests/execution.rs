use anyhow::Result;
use std::sync::Arc;
use tokenswitch_validator::{
    db::Db,
    models::Scenario,
    runner::orchestrator::{CellCancelOutcome, Orchestrator},
    seed, store,
};

fn fixture() -> Result<Arc<Db>> {
    let db = Db::open_memory()?;
    db.with(|c|{
  seed::seed_if_empty(c,1)?;
  c.execute_batch("INSERT INTO environments(slug,name,allow_inference,created_at,updated_at) VALUES('test','test',1,1,1);
   UPDATE agents SET enabled=1;
   INSERT INTO targets(environment_id,provider_id,base_url,api_key,protocols,share_id,model_messages,updated_at)
   SELECT 1,id,'https://example.invalid','fake','messages','fixed','model',1 FROM providers;
   INSERT INTO runs(environment_id,scope,scenarios,trigger,status,created_at) VALUES(1,'cell','multi_turn','manual','completed',1);
   INSERT INTO cell_results(run_id,environment_id,agent_id,provider_id,status,created_at) VALUES(1,1,1,1,'pass',1);")?;
  store::set_setting(c,"daily_invocation_budget","2")?;
  store::set_setting(c,"retry_on_error","0")
 })?;
    Ok(Arc::new(db))
}

#[test]
fn reserve_cancel_and_debit_after_midnight() -> Result<()> {
    let db = fixture()?;
    let dir = tempfile::tempdir()?;
    let runner = Orchestrator::new(db.clone(), dir.path(), 2usize);
    runner.enqueue(1, 1, 1, vec![Scenario::MultiTurn])?;
    for _ in 0..9 {
        assert!(runner.enqueue(1, 1, 1, vec![Scenario::Basic]).is_err());
    }
    assert_eq!(runner.queue_len()?, 1);
    assert!(runner.enqueue(1, 1, 2, vec![Scenario::Basic]).is_err());
    assert_eq!(
        runner.cancel_cell(1, 1, 1)?,
        CellCancelOutcome::QueuedRemoved(1)
    );
    runner.enqueue(1, 1, 2, vec![Scenario::Basic])?;
    runner.cancel_cell(1, 1, 2)?;
    db.with(|c|{
  c.execute_batch("INSERT INTO scenario_results(cell_result_id,scenario,status,created_at) VALUES(1,'multi_turn','running',1);
    UPDATE scenario_results SET attempts=attempts+1;
    DELETE FROM runs;")?;
  let units=c.query_row("SELECT sum(units) FROM invocation_debits WHERE at>1",[],|r|r.get::<_,i64>(0))?;
  assert_eq!(units,2);
  Ok(())
 })?;
    assert!(runner
        .enqueue(1, 1, 2, vec![Scenario::Basic])
        .unwrap_err()
        .to_string()
        .contains("预算"));
    Ok(())
}

#[test]
fn model_change_cannot_reuse_previous_revision_even_after_reverting() -> Result<()> {
    fixture()?.with(|c|{
  assert_eq!(store::conclusions(c,1)?.len(),1);
  c.execute_batch("UPDATE targets SET model_messages='changed'; UPDATE targets SET model_messages='model';")?;
  assert!(store::conclusions(c,1)?.is_empty());
  assert!(store::cell_result_in_mode(c,1,1,1,"default",Some(1))?.is_some());
  Ok(())
 })
}

#[test]
fn failed_import_rolls_back_credentials_bindings_and_evidence() -> Result<()> {
    use tokenswitch_validator::router_import::{apply_import, CardPlan};
    fixture()?.with(|c|{
        c.execute_batch("INSERT INTO zen_share_bindings VALUES(1,'fixed','codex','old','old-url');
        CREATE TRIGGER injected_failure BEFORE INSERT ON zen_share_bindings BEGIN SELECT RAISE(ABORT,'fixture failure'); END;")?;
        let before=store::get_environment(c,1)?.unwrap();
        let context=store::execution_context(c,1,1,1)?;
        let mut plan=CardPlan::default();
        plan.zen_bindings.insert(("fixed".into(),"codex".into()),("new".into(),"new-url".into()));
        let error=apply_import(c,&before,&plan,"rotated",3).unwrap_err();
        assert!(error.to_string().contains("fixture failure"),"{error}");
        let after=store::get_environment(c,1)?.unwrap();
        assert_eq!(after.revision,before.revision);
        assert_eq!(after.default_api_key,before.default_api_key);
        assert_eq!(context,store::execution_context(c,1,1,1)?);
        assert_eq!(c.query_row("SELECT provider_id FROM zen_share_bindings",[],|r|r.get::<_,String>(0))?,"old");
        assert_eq!(store::conclusions(c,1)?.len(),1);
        Ok(())
    })
}

#[test]
fn missing_invocation_permission_is_not_a_revocation() {
    let payload = serde_json::json!({"shareId":"x","shareName":"fixture","shareStatus":"active"});
    assert!(
        serde_json::from_value::<tokenswitch_validator::router_client::UserShareView>(payload)
            .is_err()
    );
}

#[cfg(unix)]
#[test]
fn ssh_cleanup_cannot_claim_success_without_a_valid_process_group() -> Result<()> {
    use tokenswitch_validator::runner::ssh::remote_kill_script;
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("turn.pgid");
    let script = remote_kill_script(path.to_str().unwrap());
    for invalid in [None, Some("not-a-number"), Some("1"), Some("0")] {
        if let Some(value) = invalid {
            std::fs::write(&path, value)?;
        }
        assert!(!std::process::Command::new("bash")
            .arg("-c")
            .arg(&script)
            .status()?
            .success());
    }
    Ok(())
}

#[test]
fn compare_only_conclusive_results_with_matching_inputs() -> Result<()> {
    fixture()?.with(|c| {
        let add = |status:&str| c.execute("INSERT INTO cell_results(run_id,environment_id,agent_id,provider_id,status,created_at) VALUES(1,1,1,1,?1,2)",[status]);
        add("error")?;
        assert_eq!(store::conclusions(c,1)?.len(),1);
        add("fail")?;
        assert!(tokenswitch_validator::matrix::has_regression(&store::conclusions(c,1)?));
        for field in ["scenario_set","judgement_version","agent_version","binary_sha256","model"] {
            c.execute_batch("SAVEPOINT field")?;
            c.execute(&format!("UPDATE cell_results SET {field}=99 WHERE id=3"),[])?;
            assert_eq!(store::conclusions(c,1)?.len(),1,"{field}");
            c.execute_batch("ROLLBACK TO field; RELEASE field")?;
        }
        Ok(())
    })
}

#[test]
fn environment_and_session_cleanup_commit_together() -> Result<()> {
    fixture()?.with(|c| {
        let key="router_refresh_token.1";
        store::set_setting(c,key,"fixture")?;
        c.execute_batch("CREATE TRIGGER block_cleanup BEFORE DELETE ON settings BEGIN SELECT RAISE(ABORT,'rollback'); END;")?;
        assert!(store::delete_environment(c,1).is_err());
        assert!(store::get_environment(c,1)?.is_some());
        assert_eq!(store::get_setting(c,key)?.as_deref(),Some("fixture"));
        c.execute_batch("DROP TRIGGER block_cleanup; UPDATE environments SET router_url='https://example.invalid'")?;
        assert!(store::get_setting(c,key)?.is_none());
        store::set_setting(c,key,"fixture")?;
        c.execute_batch("UPDATE environments SET admin_email='new@example.invalid'")?;
        assert!(store::get_setting(c,key)?.is_none());
        store::set_setting(c,key,"fixture")?;
        assert!(store::delete_environment(c,1)?);
        assert!(store::get_setting(c,key)?.is_none());
        Ok(())
    })
}

#[tokio::test]
async fn old_queue_cannot_follow_reused_machine_and_revocation_allows_cancel() -> Result<()> {
    let db = fixture()?;
    let dir = tempfile::tempdir()?;
    let runner = Orchestrator::new(db.clone(), dir.path(), 1usize);
    db.with(|c| {
        store::assign_agent_machine(c, 1, store::upsert_machine(c, "192.0.2.1", 22, 1)?, 1)
    })?;
    runner.enqueue(1, 1, 1, vec![Scenario::Basic])?;
    db.with(|c| {
        store::delete_machine(c, 1)?;
        store::assign_agent_machine(c, 1, store::upsert_machine(c, "192.0.2.2", 22, 2)?, 2)?;
        c.execute("UPDATE agents SET enabled=1 WHERE id=1", [])?;
        Ok(())
    })?;
    assert!(runner.run_next().await.is_err());
    runner.enqueue(1, 1, 1, vec![Scenario::Basic])?;
    db.with(|c| {
        Ok(c.execute_batch("UPDATE environments SET allow_inference=0;DELETE FROM targets;")?)
    })?;
    assert_eq!(
        runner.cancel_cell(1, 1, 1)?,
        CellCancelOutcome::QueuedRemoved(1)
    );
    assert!(!runner.busy());
    Ok(())
}

#[test]
fn v8_upgrade_preserves_remote_history_without_claiming_it() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("validator.db");
    let c = rusqlite::Connection::open(&path)?;
    c.execute_batch(include_str!("../migrations/init.sql"))?;
    c.execute_batch(include_str!("../migrations/0008_evidence.sql"))?;
    seed::seed_if_empty(&c, 1)?;
    store::assign_agent_machine(&c, 1, store::upsert_machine(&c, "192.0.2.1", 22, 1)?, 1)?;
    c.execute_batch("PRAGMA user_version=8;
        INSERT INTO environments(slug,name,created_at,updated_at) VALUES('demo','demo',1,1);
        INSERT INTO targets(environment_id,provider_id,updated_at) VALUES(1,1,1);
        INSERT INTO runs(environment_id,scope,scenarios,trigger,status,created_at) VALUES(1,'cell','basic','manual','completed',1);
        INSERT INTO cell_results(run_id,environment_id,agent_id,provider_id,status,created_at) VALUES(1,1,1,1,'pass',1);")?;
    assert!(c.prepare("SELECT 1 FROM current_results")?.exists([])?);
    drop(c);
    Db::open(&path)?.with(|c| {
        assert!(c.prepare("SELECT 1 FROM cell_results")?.exists([])?);
        assert!(store::conclusions(c, 1)?.is_empty());
        Ok(())
    })
}

#[test]
fn refuse_missing_debit_or_context_objects_before_and_after_upgrade() -> Result<()> {
    for version in [8, 9] {
        for object in [
            "TRIGGER debit_first",
            "TRIGGER debit_retry",
            "TRIGGER capture_context",
            "TRIGGER target_revision",
            "INDEX idx_result_context",
            "VIEW current_results",
        ] {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("validator.db");
            let c = rusqlite::Connection::open(&path)?;
            c.execute_batch(include_str!("../migrations/init.sql"))?;
            c.execute_batch(include_str!("../migrations/0008_evidence.sql"))?;
            if version == 9 {
                c.execute_batch(include_str!("../migrations/0009_identity.sql"))?;
            }
            c.execute_batch(&format!("PRAGMA user_version={version};DROP {object};"))?;
            drop(c);
            assert!(Db::open(&path).is_err(), "{version} {object}");
        }
    }
    Ok(())
}
