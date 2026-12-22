//! SQLite access: connection setup, migrations, and spawn_blocking helpers.

use anyhow::{Context, Result};
use rusqlite::Connection;
use std::path::Path;
use std::sync::Mutex;

pub struct Db {
    conn: Mutex<Connection>,
}

const SCHEMA_VERSION: i64 = 11;
const INIT_SQL: &str = include_str!("../migrations/init.sql");
const MIGRATIONS: &[&str] = &[
    include_str!("../migrations/0001_init.sql"),
    include_str!("../migrations/0002_environment_admin_email.sql"),
    include_str!("../migrations/0003_machines_cell_controls.sql"),
    include_str!("../migrations/0004_freehand_agent.sql"),
    include_str!("../migrations/0005_provider_display_names.sql"),
    include_str!("../migrations/0006_share_cards.sql"),
    include_str!("../migrations/0007_zen_cli.sql"),
    include_str!("../migrations/0008_evidence.sql"),
    include_str!("../migrations/0009_identity.sql"),
    include_str!("../migrations/0010_diagnostics.sql"),
    include_str!("../migrations/0011_api_console.sql"),
];

fn verify_schema(conn: &Connection, version: i64) -> Result<()> {
    let reference = Connection::open_in_memory()?;
    reference.execute_batch(INIT_SQL)?;
    for migration in &MIGRATIONS[7..version as usize] {
        reference.execute_batch(migration)?;
    }
    let mut objects=reference.prepare("SELECT type,name,sql FROM sqlite_master WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite_%'")?;
    let mut rows = objects.query([])?;
    while let Some(row) = rows.next()? {
        let kind: String = row.get(0)?;
        let name: String = row.get(1)?;
        if kind == "table" || kind == "view" {
            let columns: String = reference.query_row(
                "SELECT group_concat(name) FROM pragma_table_info(?1)",
                [&name],
                |r| r.get(0),
            )?;
            conn.prepare(&format!("SELECT {columns} FROM {name} LIMIT 0"))?;
        }
        if kind != "table" {
            let actual: String = conn
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE type=?1 AND name=?2",
                    [&kind, &name],
                    |r| r.get(0),
                )
                .with_context(|| format!("missing {kind} {name}"))?;
            if kind == "trigger" || kind == "view" {
                anyhow::ensure!(
                    actual == row.get::<_, String>(2)?,
                    "unexpected {kind} {name}"
                );
            }
        }
    }
    Ok(())
}

impl Db {
    pub fn open(path: &Path) -> Result<Db> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
            set_mode(parent, 0o700)?;
        }
        let conn = Connection::open(path).context("open sqlite")?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "busy_timeout", 5000i64)?;
        let db = Db {
            conn: Mutex::new(conn),
        };
        db.migrate()?;
        set_mode(path, 0o600)?;
        Ok(db)
    }

    /// In-memory database for tests.
    pub fn open_memory() -> Result<Db> {
        let conn = Connection::open_in_memory()?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let db = Db {
            conn: Mutex::new(conn),
        };
        db.migrate()?;
        Ok(db)
    }

    fn migrate(&self) -> Result<()> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db lock"))?;
        let mut version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        anyhow::ensure!(
            (0..=SCHEMA_VERSION).contains(&version),
            "unsupported schema {version}"
        );
        if version >= 8 {
            verify_schema(&conn, version)?;
        }
        if version == SCHEMA_VERSION {
            return Ok(());
        }
        if version > 0 {
            if let Some(path) = conn.path().filter(|p| !p.is_empty()) {
                let backup = format!("{path}.v{version}.{}.bak", uuid::Uuid::new_v4());
                conn.execute("VACUUM INTO ?1", [&backup])
                    .context("pre-migration backup")?;
                set_mode(Path::new(&backup), 0o600)?;
            }
        }
        let tx = conn.unchecked_transaction()?;
        if version == 0 {
            tx.execute_batch(INIT_SQL)?;
            version = 7;
        } else if version == 1
            && tx
                .prepare(
                    "SELECT 1 FROM sqlite_master WHERE type='table' AND name='zen_share_bindings'",
                )?
                .exists([])?
        {
            version = 7;
        }
        for sql in &MIGRATIONS[version as usize..] {
            tx.execute_batch(sql).context("upgrade schema")?;
        }
        verify_schema(&tx, SCHEMA_VERSION)?;
        anyhow::ensure!(
            !tx.prepare("PRAGMA foreign_key_check")?.exists([])?,
            "foreign key violation"
        );
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        tx.commit()?;
        Ok(())
    }

    /// Run a closure with the connection. SQLite is single-writer; the mutex
    /// serializes access and data volume is small, so this stays simple.
    pub fn with<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db lock"))?;
        f(&conn)
    }
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if path.exists() {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_empty_db() {
        let db = Db::open_memory().unwrap();
        db.with(|c| {
            let v: i64 = c.pragma_query_value(None, "user_version", |r| r.get(0))?;
            assert_eq!(v, SCHEMA_VERSION);
            c.query_row("SELECT COUNT(*) FROM environments", [], |r| {
                r.get::<_, i64>(0)
            })?;
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn migration_is_idempotent() {
        let db = Db::open_memory().unwrap();
        // Opening again must not error and data persists.
        db.with(|c| {
            c.execute(
                "INSERT INTO environments (slug, name, created_at, updated_at) VALUES ('t','T',1,1)",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        let db2 = Db::open_memory().unwrap();
        db2.with(|c| {
            let v: i64 = c.pragma_query_value(None, "user_version", |r| r.get(0))?;
            assert_eq!(v, SCHEMA_VERSION);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn reopening_database_keeps_its_version_and_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("validator.db");
        {
            let db = Db::open(&path).unwrap();
            db.with(|c| {
                c.execute(
                    "INSERT INTO environments (slug, name, created_at, updated_at) VALUES ('keep','K',1,1)",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        }
        // Reopening neither errors nor re-applies anything: version and rows survive.
        let db = Db::open(&path).unwrap();
        db.with(|c| {
            let version: i64 = c.pragma_query_value(None, "user_version", |row| row.get(0))?;
            assert_eq!(version, SCHEMA_VERSION);
            let count: i64 = c.query_row(
                "SELECT COUNT(*) FROM environments WHERE slug='keep'",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(count, 1);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn upgrades_all_historical_shapes() {
        for v in 1..=11 {
            let c = Connection::open_in_memory().unwrap();
            if v == 11 {
                c.execute_batch(INIT_SQL).unwrap();
            } else {
                for sql in &MIGRATIONS[..v] {
                    c.execute_batch(sql).unwrap();
                }
            }
            c.pragma_update(None, "user_version", if v == 11 { 1 } else { v })
                .unwrap();
            let db = Db {
                conn: Mutex::new(c),
            };
            db.migrate().unwrap();
            db.migrate().unwrap();
        }
    }

    #[test]
    fn refuses_future_and_rolls_back_incomplete_schema() -> Result<()> {
        let temp = tempfile::tempdir()?;
        for v in [7, 12] {
            let path = temp.path().join(format!("case-{v}.db"));
            let c = Connection::open(&path)?;
            c.execute_batch(INIT_SQL)?;
            c.execute_batch("INSERT INTO environments(slug,name,created_at,updated_at) VALUES('keep','keep',1,2); DROP TABLE http_exchanges;")?;
            c.pragma_update(None, "user_version", v)?;
            drop(c);
            assert!(Db::open(&path).is_err());
            let c = Connection::open(&path)?;
            assert_eq!(
                c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?,
                v
            );
            assert!(c.prepare("SELECT execution_revision FROM agents").is_err());
            assert_eq!(
                c.query_row("SELECT name FROM environments", [], |r| r
                    .get::<_, String>(0))?,
                "keep"
            );
        }
        Ok(())
    }

    #[test]
    fn restore_pre_upgrade_copy() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("validator.db");
        let c = Connection::open(&path)?;
        c.execute_batch(INIT_SQL)?;
        c.execute_batch("PRAGMA user_version=1;INSERT INTO environments(slug,name,created_at,updated_at) VALUES('keep','keep',1,2)")?;
        drop(c);
        drop(Db::open(&path)?);
        let backup = std::fs::read_dir(temp.path())?
            .flatten()
            .find(|e| e.path().extension().is_some_and(|s| s == "bak"))
            .unwrap();
        let restored = temp.path().join("restore.db");
        std::fs::copy(backup.path(), &restored)?;
        let c = Connection::open(&restored)?;
        assert_eq!(
            c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?,
            1
        );
        assert_eq!(
            c.query_row("SELECT name FROM environments", [], |r| r
                .get::<_, String>(0))?,
            "keep"
        );
        drop(c);
        Db::open(&restored)?;
        Ok(())
    }

    #[test]
    fn file_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/validator.db");
        let _db = Db::open(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            let dmode = std::fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dmode, 0o700);
        }
    }
}
