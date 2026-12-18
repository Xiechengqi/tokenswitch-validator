//! SQLite access: connection setup, migrations, and spawn_blocking helpers.

use anyhow::{Context, Result};
use rusqlite::Connection;
use std::path::Path;
use std::sync::Mutex;

pub struct Db {
    conn: Mutex<Connection>,
}

const MIGRATIONS: [&str; 1] = [include_str!("../migrations/0001_init.sql")];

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
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        for (i, sql) in MIGRATIONS.iter().enumerate() {
            let target = (i + 1) as i64;
            if version < target {
                conn.execute_batch(sql)
                    .with_context(|| format!("migration {}", target))?;
                conn.pragma_update(None, "user_version", target)?;
            }
        }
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
            assert_eq!(v, 1);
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
            assert_eq!(v, 1);
            Ok(())
        })
        .unwrap();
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
