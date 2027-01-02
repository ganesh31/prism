//! All engine state lives in one SQLite file (docs/adr/0002).
//!
//! [`Store`] opens the file, runs the migrations and serves typed settings
//! sections, the symbol master (`instruments`), the paper broker's book
//! behind [`PaperStore`], and the watchlists. Candles are not stored
//! (docs/adr/0007). Other tables arrive with the tickets that first use them, each
//! as a new migration.
//!
//! Encoding: money and prices are `TEXT` holding the `Decimal` string, never
//! `REAL`; times are `INTEGER` Unix milliseconds in UTC.

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use prism_core::SettingsSection;
use rusqlite::{Connection, OptionalExtension, params};
use rusqlite_migration::{M, Migrations};
use rust_decimal::Decimal;
use serde::{Serialize, de::DeserializeOwned};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex, PoisonError};

mod instruments;
mod paper;
mod watchlists;

pub use paper::{PaperOrder, PaperPosition, PaperStore};
pub use watchlists::{MAX_SYMBOLS, Saved, Starter, Watchlist, Watchlists};

/// The file name inside the data directory.
pub const DB_FILE: &str = "prism.db";

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("migration failed: {0}")]
    Migration(#[from] rusqlite_migration::Error),
    #[error("cannot create data directory {path}: {source}")]
    DataDir {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("no data directory for this OS user; pass --data-dir")]
    NoDataDir,
    #[error("stored value is invalid: {0}")]
    Corrupt(String),
    #[error("background task failed: {0}")]
    Task(String),
}

pub type StoreResult<T> = Result<T, StoreError>;

fn migrations() -> Migrations<'static> {
    Migrations::new(vec![
        M::up(include_str!("../migrations/0001_candles_and_settings.sql")),
        M::up(include_str!("../migrations/0002_instruments.sql")),
        M::up(include_str!("../migrations/0003_history_coverage.sql")),
        M::up(include_str!("../migrations/0004_coverage_checked.sql")),
        M::up(include_str!("../migrations/0005_paper.sql")),
        M::up(include_str!("../migrations/0006_watchlists.sql")),
        M::up(include_str!("../migrations/0007_drop_candles.sql")),
    ])
}

/// The OS data directory for Prism, e.g. `~/.local/share/prism` on Linux,
/// `~/Library/Application Support/prism` on macOS, `%APPDATA%\prism\data`
/// on Windows.
pub fn default_data_dir() -> StoreResult<PathBuf> {
    directories::ProjectDirs::from("", "", "prism")
        .map(|d| d.data_dir().to_path_buf())
        .ok_or(StoreError::NoDataDir)
}

/// The engine's database. Cheap to clone; every clone shares one
/// connection. Async callers go through `spawn_blocking`.
#[derive(Clone)]
pub struct Store {
    conn: Arc<Mutex<Connection>>,
    path: Option<PathBuf>,
}

impl Store {
    /// Opens `prism.db` in `data_dir`, creating the directory and file if
    /// needed, and brings the schema up to date.
    pub fn open_in(data_dir: &Path) -> StoreResult<Self> {
        std::fs::create_dir_all(data_dir).map_err(|source| StoreError::DataDir {
            path: data_dir.to_path_buf(),
            source,
        })?;
        let path = data_dir.join(DB_FILE);
        let conn = Connection::open(&path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        Self::init(conn, Some(path))
    }

    /// A throwaway database for tests.
    pub fn open_in_memory() -> StoreResult<Self> {
        Self::init(Connection::open_in_memory()?, None)
    }

    fn init(mut conn: Connection, path: Option<PathBuf>) -> StoreResult<Self> {
        conn.pragma_update(None, "foreign_keys", "ON")?;
        migrations().to_latest(&mut conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            path,
        })
    }

    /// The database file, or `None` in memory.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Runs `f` with the connection. Blocking: from async code use
    /// [`Store::run`].
    pub fn with_conn<T>(
        &self,
        f: impl FnOnce(&mut Connection) -> StoreResult<T>,
    ) -> StoreResult<T> {
        let mut conn = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        f(&mut conn)
    }

    /// Runs `f` with the connection on tokio's blocking pool.
    pub async fn run<T, F>(&self, f: F) -> StoreResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> StoreResult<T> + Send + 'static,
    {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.with_conn(f))
            .await
            .map_err(|e| StoreError::Task(e.to_string()))?
    }

    /// Reads a settings section; a missing row gives its defaults.
    pub fn load_settings<T: SettingsSection>(&self) -> StoreResult<T> {
        let json: Option<String> = self.with_conn(|c| {
            Ok(
                c.query_row("SELECT value FROM settings WHERE key = ?1", [T::KEY], |r| {
                    r.get(0)
                })
                .optional()?,
            )
        })?;
        match json {
            None => Ok(T::default()),
            Some(j) => serde_json::from_str(&j)
                .map_err(|e| StoreError::Corrupt(format!("settings {:?}: {e}", T::KEY))),
        }
    }

    /// Writes a settings section, replacing the stored row.
    pub fn save_settings<T: SettingsSection>(&self, value: &T) -> StoreResult<()> {
        let json = serde_json::to_string(value)
            .map_err(|e| StoreError::Corrupt(format!("settings {:?}: {e}", T::KEY)))?;
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO settings (key, value) VALUES (?1, ?2)
                 ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                params![T::KEY, json],
            )?;
            Ok(())
        })
    }
}

fn to_ms(t: DateTime<Utc>) -> i64 {
    t.timestamp_millis()
}

fn from_ms(ms: i64) -> StoreResult<DateTime<Utc>> {
    Utc.timestamp_millis_opt(ms)
        .single()
        .ok_or_else(|| StoreError::Corrupt(format!("time {ms}")))
}

fn decimal(s: &str) -> StoreResult<Decimal> {
    Decimal::from_str(s).map_err(|e| StoreError::Corrupt(format!("decimal {s:?}: {e}")))
}

/// A unit enum as its serde name, e.g. `NSE_INDEX` or `future`.
fn code<T: Serialize>(v: &T) -> String {
    match serde_json::to_value(v) {
        Ok(serde_json::Value::String(s)) => s,
        other => unreachable!("not a unit enum: {other:?}"),
    }
}

fn parse<T: DeserializeOwned>(s: String) -> StoreResult<T> {
    serde_json::from_value(serde_json::Value::String(s.clone()))
        .map_err(|e| StoreError::Corrupt(format!("field {s:?}: {e}")))
}

fn date(s: &str) -> StoreResult<NaiveDate> {
    NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .map_err(|e| StoreError::Corrupt(format!("date {s:?}: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use serde::{Deserialize, Serialize};

    #[test]
    fn migrations_are_valid() {
        migrations().validate().unwrap();
    }

    #[test]
    fn fresh_file_gets_the_schema_and_reopens() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("a").join("b");
        let store = Store::open_in(&nested).unwrap();
        assert_eq!(store.path(), Some(nested.join(DB_FILE).as_path()));
        let tables: Vec<String> = store
            .with_conn(|c| {
                let mut s =
                    c.prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")?;
                Ok(s.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?)
            })
            .unwrap();
        assert_eq!(
            tables,
            [
                "instruments",
                "paper_orders",
                "paper_positions",
                "settings",
                "sqlite_sequence",
                "symbol_master",
                "watchlist_symbols",
                "watchlists",
                "watchlists_state"
            ]
        );
        drop(store);
        // Reopening runs no migration twice.
        Store::open_in(&nested).unwrap();
    }

    #[test]
    fn an_older_file_loses_its_candles_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let mut old = Connection::open(dir.path().join(DB_FILE)).unwrap();
        migrations().to_version(&mut old, 6).unwrap();
        old.execute_batch(
            "INSERT INTO candles VALUES ('NSE:INFY', '1m', 0, '1', '1', '1', '1', 1);
             INSERT INTO history_coverage VALUES ('NSE:INFY', '1m', 0, 0, NULL);
             INSERT INTO settings VALUES ('demo', '{\"limit\":\"7\"}');
             INSERT INTO watchlists VALUES (1, 'IT', 0);
             INSERT INTO watchlist_symbols VALUES (1, 0, 'NSE', 'INFY');
             INSERT INTO paper_orders VALUES ('1', NULL, 'NSE', 'INFY', 'BUY', 5, 'MARKET',
               'CNC', NULL, NULL, NULL, 'complete', 0, 5, '1500.05', NULL, 0, 0);
             INSERT INTO paper_positions VALUES ('NSE', 'INFY', 'CNC', 5, '1500.05', '0',
               NULL, '2026-12-31');",
        )
        .unwrap();
        drop(old);

        let store = Store::open_in(dir.path()).unwrap();
        let count = |what: &str| -> i64 {
            let sql = format!("SELECT count(*) FROM {what}");
            store
                .with_conn(|c| Ok(c.query_row(&sql, [], |r| r.get(0))?))
                .unwrap()
        };
        let gone = "sqlite_master WHERE name IN ('candles', 'history_coverage')";
        assert_eq!(count(gone), 0);
        for kept in ["watchlist_symbols", "paper_orders", "paper_positions"] {
            assert_eq!(count(kept), 1, "{kept}");
        }
        assert_eq!(store.load_settings::<Demo>().unwrap().limit, dec!(7));
        assert_eq!(store.watchlists().unwrap().lists[0].name, "IT");
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    #[serde(default)]
    struct Demo {
        limit: Decimal,
        enabled: bool,
    }

    impl Default for Demo {
        fn default() -> Self {
            Self {
                limit: dec!(200000),
                enabled: true,
            }
        }
    }

    impl SettingsSection for Demo {
        const KEY: &'static str = "demo";
    }

    #[test]
    fn missing_settings_row_gives_defaults() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(store.load_settings::<Demo>().unwrap(), Demo::default());
    }

    #[test]
    fn settings_round_trip_and_fill_new_fields() {
        let store = Store::open_in_memory().unwrap();
        let custom = Demo {
            limit: dec!(50000.50),
            enabled: false,
        };
        store.save_settings(&custom).unwrap();
        assert_eq!(store.load_settings::<Demo>().unwrap(), custom);
        store.save_settings(&Demo::default()).unwrap();
        assert_eq!(store.load_settings::<Demo>().unwrap(), Demo::default());

        // A row written before `enabled` existed still loads.
        store
            .with_conn(|c| {
                c.execute(
                    "UPDATE settings SET value = '{\"limit\":\"1\"}' WHERE key = 'demo'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        let old = store.load_settings::<Demo>().unwrap();
        assert_eq!(old.limit, dec!(1));
        assert!(old.enabled);
    }

    #[test]
    fn corrupt_settings_row_is_an_error_not_defaults() {
        let store = Store::open_in_memory().unwrap();
        store
            .with_conn(|c| {
                c.execute(
                    "INSERT INTO settings (key, value) VALUES ('demo', 'not json')",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(matches!(
            store.load_settings::<Demo>(),
            Err(StoreError::Corrupt(_))
        ));
    }
}
