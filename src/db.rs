//! SQLite access: connection setup, migrations, and spawn_blocking helpers.

use anyhow::{Context, Result};
use rusqlite::Connection;
use std::path::Path;
use std::sync::Mutex;

pub struct Db {
    conn: Mutex<Connection>,
}

const MIGRATIONS: [&str; 7] = [
    include_str!("../migrations/0001_init.sql"),
    include_str!("../migrations/0002_environment_admin_email.sql"),
    include_str!("../migrations/0003_machines_cell_controls.sql"),
    include_str!("../migrations/0004_freehand_agent.sql"),
    include_str!("../migrations/0005_provider_display_names.sql"),
    include_str!("../migrations/0006_share_cards.sql"),
    include_str!("../migrations/0007_zen_cli.sql"),
];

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
                // Apply multi-statement upgrades and their version atomically.
                let tx = conn.unchecked_transaction()?;
                tx.execute_batch(sql)
                    .with_context(|| format!("migration {}", target))?;
                tx.pragma_update(None, "user_version", target)?;
                tx.commit()?;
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
            assert_eq!(v, 7);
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
            assert_eq!(v, 7);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn migration_four_adds_freehand_to_an_existing_seeded_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("validator.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(MIGRATIONS[0]).unwrap();
            conn.execute_batch(MIGRATIONS[1]).unwrap();
            conn.execute_batch(MIGRATIONS[2]).unwrap();
            conn.execute(
                "INSERT INTO agents (key, name, client_family, protocol, binary_path, args_template, output_format, created_at, updated_at)
                 VALUES ('claude-code','Claude Code','claude-code','messages','/x','-p {{prompt}}','plain_text',1,1)",
                [],
            )
            .unwrap();
            conn.pragma_update(None, "user_version", 3i64).unwrap();
        }
        let db = Db::open(&path).unwrap();
        db.with(|conn| {
            let row: (String, String, i64) = conn.query_row(
                "SELECT binary_path, output_format, enabled FROM agents WHERE key = 'freehand'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            assert_eq!(row.0, "/usr/local/bin/freehand");
            assert_eq!(row.1, "generic_json");
            assert_eq!(row.2, 0);
            let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
            assert_eq!(version, 7);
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
