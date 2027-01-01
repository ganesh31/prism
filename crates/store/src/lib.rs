//! All engine state lives in one SQLite file (docs/adr/0002).
//!
//! [`Store`] opens the file, runs the migrations and serves candles behind
//! the [`CandleStore`] trait, typed settings sections, the symbol master
//! (`instruments`), the paper broker's book behind [`PaperStore`], and the
//! watchlists. Other tables arrive with the tickets that first use them, each
//! as a new migration.
//!
//! Encoding: money and prices are `TEXT` holding the `Decimal` string, never
//! `REAL`; times are `INTEGER` Unix milliseconds in UTC.

use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use prism_core::{Candle, InstrumentKey, SettingsSection, Timeframe, ist_date};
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

/// The stretch of an instrument's candles that history has filled in
/// without a hole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Coverage {
    pub from: DateTime<Utc>,
    /// The start of the newest bar history gave. It may have been fetched
    /// before it was final, so the next fetch starts with it.
    pub last: DateTime<Utc>,
    /// When that bar was read; `None` if an older version saved this.
    pub checked: Option<DateTime<Utc>>,
}

/// Where candles are kept. SQLite now; a DuckDB store can replace it with
/// backtesting in Phase 2.
#[async_trait]
pub trait CandleStore: Send + Sync {
    /// Writes candles; one already stored at the same instrument, timeframe
    /// and time is overwritten, never duplicated.
    async fn upsert_candles(
        &self,
        instrument: &InstrumentKey,
        timeframe: Timeframe,
        candles: &[Candle],
    ) -> StoreResult<()>;

    /// Writes a candle built from ticks, unless one is stored for its time:
    /// history wins for finished minutes.
    async fn insert_missing_candle(
        &self,
        instrument: &InstrumentKey,
        timeframe: Timeframe,
        candle: &Candle,
    ) -> StoreResult<()>;

    /// Candles with bar starts in `[from, to)`, oldest first.
    async fn candles(
        &self,
        instrument: &InstrumentKey,
        timeframe: Timeframe,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> StoreResult<Vec<Candle>>;

    /// The start of the newest stored bar, for fetching only the gap.
    async fn last_candle_time(
        &self,
        instrument: &InstrumentKey,
        timeframe: Timeframe,
    ) -> StoreResult<Option<DateTime<Utc>>>;

    /// The IST days with a stored candle, oldest first.
    async fn candle_dates(
        &self,
        instrument: &InstrumentKey,
        timeframe: Timeframe,
    ) -> StoreResult<Vec<NaiveDate>>;

    /// What history has filled in, or `None` before its first page.
    async fn coverage(
        &self,
        instrument: &InstrumentKey,
        timeframe: Timeframe,
    ) -> StoreResult<Option<Coverage>>;

    /// Saves it, replacing the last one. Call it after the candles it
    /// speaks for are written.
    async fn save_coverage(
        &self,
        instrument: &InstrumentKey,
        timeframe: Timeframe,
        coverage: Coverage,
    ) -> StoreResult<()>;
}

fn timeframe_code(tf: Timeframe) -> &'static str {
    match tf {
        Timeframe::Minute1 => "1m",
        Timeframe::Minute5 => "5m",
        Timeframe::Minute15 => "15m",
        Timeframe::Day1 => "1D",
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

#[async_trait]
impl CandleStore for Store {
    async fn upsert_candles(
        &self,
        instrument: &InstrumentKey,
        timeframe: Timeframe,
        candles: &[Candle],
    ) -> StoreResult<()> {
        let key = instrument.to_string();
        let tf = timeframe_code(timeframe);
        let rows = candles.to_vec();
        self.run(move |c| {
            let tx = c.transaction()?;
            {
                let mut stmt = tx.prepare_cached(
                    "INSERT INTO candles (instrument, timeframe, time, open, high, low, close, volume)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT (instrument, timeframe, time) DO UPDATE SET
                       open = excluded.open, high = excluded.high, low = excluded.low,
                       close = excluded.close, volume = excluded.volume",
                )?;
                for k in &rows {
                    let volume = i64::try_from(k.volume)
                        .map_err(|_| StoreError::Corrupt(format!("volume {}", k.volume)))?;
                    stmt.execute(params![
                        key,
                        tf,
                        to_ms(k.time),
                        k.open.to_string(),
                        k.high.to_string(),
                        k.low.to_string(),
                        k.close.to_string(),
                        volume,
                    ])?;
                }
            }
            tx.commit()?;
            Ok(())
        })
        .await
    }

    async fn insert_missing_candle(
        &self,
        instrument: &InstrumentKey,
        timeframe: Timeframe,
        candle: &Candle,
    ) -> StoreResult<()> {
        let key = instrument.to_string();
        let tf = timeframe_code(timeframe);
        let k = candle.clone();
        self.run(move |c| {
            let volume = i64::try_from(k.volume)
                .map_err(|_| StoreError::Corrupt(format!("volume {}", k.volume)))?;
            c.execute(
                "INSERT INTO candles (instrument, timeframe, time, open, high, low, close, volume)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT (instrument, timeframe, time) DO NOTHING",
                params![
                    key,
                    tf,
                    to_ms(k.time),
                    k.open.to_string(),
                    k.high.to_string(),
                    k.low.to_string(),
                    k.close.to_string(),
                    volume,
                ],
            )?;
            Ok(())
        })
        .await
    }

    async fn candles(
        &self,
        instrument: &InstrumentKey,
        timeframe: Timeframe,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> StoreResult<Vec<Candle>> {
        let key = instrument.to_string();
        let tf = timeframe_code(timeframe);
        self.run(move |c| {
            let mut stmt = c.prepare_cached(
                "SELECT time, open, high, low, close, volume FROM candles
                 WHERE instrument = ?1 AND timeframe = ?2 AND time >= ?3 AND time < ?4
                 ORDER BY time",
            )?;
            let raw = stmt
                .query_map(params![key, tf, to_ms(from), to_ms(to)], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, i64>(5)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            raw.into_iter()
                .map(|(t, o, h, l, cl, v)| {
                    Ok(Candle {
                        time: from_ms(t)?,
                        open: decimal(&o)?,
                        high: decimal(&h)?,
                        low: decimal(&l)?,
                        close: decimal(&cl)?,
                        volume: u64::try_from(v)
                            .map_err(|_| StoreError::Corrupt(format!("volume {v}")))?,
                    })
                })
                .collect()
        })
        .await
    }

    async fn last_candle_time(
        &self,
        instrument: &InstrumentKey,
        timeframe: Timeframe,
    ) -> StoreResult<Option<DateTime<Utc>>> {
        let key = instrument.to_string();
        let tf = timeframe_code(timeframe);
        self.run(move |c| {
            let ms: Option<i64> = c.query_row(
                "SELECT MAX(time) FROM candles WHERE instrument = ?1 AND timeframe = ?2",
                params![key, tf],
                |r| r.get(0),
            )?;
            ms.map(from_ms).transpose()
        })
        .await
    }

    async fn candle_dates(
        &self,
        instrument: &InstrumentKey,
        timeframe: Timeframe,
    ) -> StoreResult<Vec<NaiveDate>> {
        let key = instrument.to_string();
        let tf = timeframe_code(timeframe);
        self.run(move |c| {
            // One row per IST day (UTC + 5:30), named by its first candle.
            let mut stmt = c.prepare_cached(
                "SELECT MIN(time) FROM candles WHERE instrument = ?1 AND timeframe = ?2
                 GROUP BY (time + 19800000) / 86400000 ORDER BY 1",
            )?;
            let first = stmt
                .query_map(params![key, tf], |r| r.get(0))?
                .collect::<Result<Vec<i64>, _>>()?;
            first
                .into_iter()
                .map(|ms| Ok(ist_date(from_ms(ms)?)))
                .collect()
        })
        .await
    }

    async fn coverage(
        &self,
        instrument: &InstrumentKey,
        timeframe: Timeframe,
    ) -> StoreResult<Option<Coverage>> {
        let key = instrument.to_string();
        let tf = timeframe_code(timeframe);
        self.run(move |c| {
            c.query_row(
                "SELECT from_time, last_time, checked_time FROM history_coverage
                 WHERE instrument = ?1 AND timeframe = ?2",
                params![key, tf],
                |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, Option<i64>>(2)?)),
            )
            .optional()?
            .map(|(from, last, checked)| {
                Ok(Coverage {
                    from: from_ms(from)?,
                    last: from_ms(last)?,
                    checked: checked.map(from_ms).transpose()?,
                })
            })
            .transpose()
        })
        .await
    }

    async fn save_coverage(
        &self,
        instrument: &InstrumentKey,
        timeframe: Timeframe,
        coverage: Coverage,
    ) -> StoreResult<()> {
        let key = instrument.to_string();
        let tf = timeframe_code(timeframe);
        self.run(move |c| {
            c.execute(
                "INSERT INTO history_coverage 
                   (instrument, timeframe, from_time, last_time, checked_time)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (instrument, timeframe) DO UPDATE SET
                   from_time = excluded.from_time, last_time = excluded.last_time,
                   checked_time = excluded.checked_time",
                params![
                    key,
                    tf,
                    to_ms(coverage.from),
                    to_ms(coverage.last),
                    coverage.checked.map(to_ms)
                ],
            )?;
            Ok(())
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prism_core::Exchange;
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
                "candles",
                "history_coverage",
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

    fn t(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn bar(time: &str, close: Decimal) -> Candle {
        Candle {
            time: t(time),
            open: dec!(1500.05),
            high: dec!(1510.10),
            low: dec!(1499.95),
            close,
            volume: 12_345,
        }
    }

    #[tokio::test]
    async fn candles_round_trip_decimals_and_utc() {
        let store = Store::open_in_memory().unwrap();
        let infy = InstrumentKey::new(Exchange::Nse, "INFY");
        // 09:15 IST is 03:45 UTC.
        let k = Candle {
            time: t("2026-12-18T03:45:00Z"),
            open: dec!(1500.05),
            high: dec!(1510.10),
            low: dec!(0.05),
            close: dec!(1234567.891234),
            volume: u64::try_from(i64::MAX).unwrap(),
        };
        store
            .upsert_candles(&infy, Timeframe::Minute1, std::slice::from_ref(&k))
            .await
            .unwrap();
        let back = store
            .candles(
                &infy,
                Timeframe::Minute1,
                t("2026-12-18T00:00:00Z"),
                t("2026-12-19T00:00:00Z"),
            )
            .await
            .unwrap();
        assert_eq!(back, vec![k.clone()]);
        // Trailing zeros survive as written.
        assert_eq!(back[0].high.to_string(), "1510.10");
        let stored_close: String = store
            .with_conn(|c| Ok(c.query_row("SELECT close FROM candles", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(stored_close, "1234567.891234");
    }

    #[tokio::test]
    async fn refetch_overwrites_without_duplicates() {
        let store = Store::open_in_memory().unwrap();
        let infy = InstrumentKey::new(Exchange::Nse, "INFY");
        let tf = Timeframe::Minute1;
        let first = [
            bar("2026-12-18T03:45:00Z", dec!(1501)),
            bar("2026-12-18T03:46:00Z", dec!(1502)),
        ];
        store.upsert_candles(&infy, tf, &first).await.unwrap();
        let overlap = [
            bar("2026-12-18T03:46:00Z", dec!(1503)),
            bar("2026-12-18T03:47:00Z", dec!(1504)),
        ];
        store.upsert_candles(&infy, tf, &overlap).await.unwrap();

        let all = store
            .candles(
                &infy,
                tf,
                t("2026-12-18T00:00:00Z"),
                t("2026-12-19T00:00:00Z"),
            )
            .await
            .unwrap();
        let closes: Vec<_> = all.iter().map(|k| k.close).collect();
        assert_eq!(closes, [dec!(1501), dec!(1503), dec!(1504)]);
        assert_eq!(
            store.last_candle_time(&infy, tf).await.unwrap(),
            Some(t("2026-12-18T03:47:00Z"))
        );
    }

    #[tokio::test]
    async fn candles_are_kept_apart_by_instrument_and_timeframe() {
        let store = Store::open_in_memory().unwrap();
        let infy = InstrumentKey::new(Exchange::Nse, "INFY");
        let nifty = InstrumentKey::new(Exchange::Nfo, "NIFTY26DECFUT");
        let day = t("2026-12-18T00:00:00Z");
        store
            .upsert_candles(
                &infy,
                Timeframe::Minute1,
                &[bar("2026-12-18T03:45:00Z", dec!(1))],
            )
            .await
            .unwrap();
        store
            .upsert_candles(
                &infy,
                Timeframe::Day1,
                &[bar("2026-12-18T00:00:00Z", dec!(2))],
            )
            .await
            .unwrap();

        let end = t("2026-12-19T00:00:00Z");
        assert_eq!(
            store
                .candles(&infy, Timeframe::Day1, day, end)
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(
            store
                .candles(&nifty, Timeframe::Minute1, day, end)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store
                .last_candle_time(&nifty, Timeframe::Minute1)
                .await
                .unwrap(),
            None
        );
        // `to` is exclusive.
        let at = t("2026-12-18T03:45:00Z");
        assert!(
            store
                .candles(&infy, Timeframe::Minute1, day, at)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn dates_are_ist_days_listed_once() {
        let store = Store::open_in_memory().unwrap();
        let key = InstrumentKey::new(Exchange::Nse, "INFY");
        // 23:59 IST on the 22nd, then midnight and 09:15 on the 23rd.
        let bars = [
            "2026-12-22T18:29:00Z",
            "2026-12-22T18:30:00Z",
            "2026-12-23T03:45:00Z",
        ]
        .map(|at| bar(at, dec!(1)));
        let m1 = Timeframe::Minute1;
        store.upsert_candles(&key, m1, &bars).await.unwrap();
        let dates = store.candle_dates(&key, m1).await.unwrap();
        assert_eq!(
            dates.iter().map(ToString::to_string).collect::<Vec<_>>(),
            ["2026-12-22", "2026-12-23"]
        );
        let daily = store.candle_dates(&key, Timeframe::Day1).await.unwrap();
        assert!(daily.is_empty());
    }

    #[tokio::test]
    async fn a_tick_built_candle_never_replaces_a_stored_one() {
        let store = Store::open_in_memory().unwrap();
        let infy = InstrumentKey::new(Exchange::Nse, "INFY");
        let tf = Timeframe::Minute1;
        let at = "2026-12-18T03:45:00Z";
        let ticks = bar(at, dec!(1));
        store
            .insert_missing_candle(&infy, tf, &ticks)
            .await
            .unwrap();
        let history = [bar(at, dec!(2))];
        store.upsert_candles(&infy, tf, &history).await.unwrap();
        store
            .insert_missing_candle(&infy, tf, &ticks)
            .await
            .unwrap();
        let all = store.candles(&infy, tf, t(at), t("2026-12-19T00:00:00Z"));
        assert_eq!(all.await.unwrap(), history);
    }

    #[tokio::test]
    async fn coverage_is_kept_per_instrument_and_timeframe() {
        let store = Store::open_in_memory().unwrap();
        let infy = InstrumentKey::new(Exchange::Nse, "INFY");
        let (m1, d1) = (Timeframe::Minute1, Timeframe::Day1);
        assert_eq!(store.coverage(&infy, m1).await.unwrap(), None);
        let mut c = Coverage {
            from: t("2026-12-17T18:30:00Z"),
            last: t("2026-12-18T09:59:00Z"),
            checked: None,
        };
        store.save_coverage(&infy, m1, c).await.unwrap();
        assert_eq!(store.coverage(&infy, m1).await.unwrap(), Some(c));
        c.from = t("2026-12-10T18:30:00Z");
        c.checked = Some(t("2026-12-18T10:05:00Z"));
        store.save_coverage(&infy, m1, c).await.unwrap();
        assert_eq!(store.coverage(&infy, m1).await.unwrap(), Some(c));
        assert_eq!(store.coverage(&infy, d1).await.unwrap(), None);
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
