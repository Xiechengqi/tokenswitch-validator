//! Expire completed runs' files only. Never traverse links or remove SQL evidence.
use crate::{db::Db, store};
use anyhow::Result;
use std::{fs, path::Path};

pub fn sweep(db: &Db, root: &Path, now: i64) -> Result<()> {
    let cutoff = db.with(|c| {
        c.execute(
            "UPDATE ops_artifacts SET content=NULL WHERE content IS NOT NULL AND expires<=?1",
            [now],
        )?;
        let last = store::get_setting(c, "artifact_sweep_at")?.and_then(|s| s.parse::<i64>().ok());
        if last.is_some_and(|t| now.saturating_sub(t) < 86_400_000) {
            return Ok(None);
        }
        let days = store::load_settings(c)?.artifact_retention_days;
        Ok((days > 0).then(|| now.saturating_sub(days.saturating_mul(86_400_000))))
    })?;
    let Some(cutoff) = cutoff else { return Ok(()) };
    let base = root.join("artifacts");
    let mut removed = 0;
    let mut failed = 0;
    for kind in ["raw", "public"] {
        let dir = base.join(kind);
        if base.is_symlink() || dir.is_symlink() {
            failed += 1;
            continue;
        }
        if !dir.try_exists()? {
            continue;
        }
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let Ok(id) = name.to_string_lossy().parse::<i64>() else {
                continue;
            };
            if id <= 0
                || name != std::ffi::OsStr::new(&id.to_string())
                || !entry.file_type()?.is_dir()
            {
                continue;
            }
            if db.with(|c|Ok(c.prepare_cached("SELECT 1 FROM runs WHERE id=?1 AND finished_at>0 AND finished_at<?2 AND status NOT IN ('running','queued')")?.exists([id,cutoff])?))?{
                if fs::remove_dir_all(entry.path()).is_ok(){removed+=1}else{failed+=1}
            }
        }
    }
    db.with(|c| {
        store::set_setting(
            c,
            "artifact_sweep_result",
            &format!("removed={removed}, failed={failed}"),
        )?;
        store::set_setting(c, "artifact_sweep_at", &now.to_string())
    })?;
    anyhow::ensure!(
        failed == 0,
        "{failed} artifact directories could not be cleaned"
    );
    Ok(())
}

#[test]
fn only_completed_known_runs_expire() -> Result<()> {
    let root = tempfile::tempdir()?;
    let db = Db::open_memory()?;
    db.with(|c|{c.execute_batch("INSERT INTO environments(slug,name,created_at,updated_at) VALUES('t','t',1,1);
    INSERT INTO runs(environment_id,scope,scenarios,trigger,status,created_at,finished_at) VALUES(1,'','','','completed',1,2),(1,'','','','running',1,NULL);")?;Ok(())})?;
    let raw = root.path().join("artifacts/raw");
    for name in ["1", "2", "3", "01"] {
        fs::create_dir_all(raw.join(name))?;
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&raw, root.path().join("artifacts/public"))?;
    let result = sweep(&db, root.path(), 99 * 86_400_000);
    assert_eq!(result.is_err(), cfg!(unix));
    assert!(!raw.join("1").exists());
    for name in ["2", "3", "01"] {
        assert!(raw.join(name).exists());
    }
    Ok(())
}
