//! The symbol master's table: swapped whole, in one transaction, so the old
//! copy stays until the new one has loaded.

use crate::{Store, StoreError, StoreResult, decimal, from_ms, to_ms};
use chrono::{DateTime, NaiveDate, Utc};
use prism_core::{Instrument, InstrumentKey};
use rusqlite::{OptionalExtension, Row, params};
use serde::{Serialize, de::DeserializeOwned};

/// A unit enum as its serde name, e.g. `NSE_INDEX` or `future`.
fn code<T: Serialize>(v: &T) -> String {
    match serde_json::to_value(v) {
        Ok(serde_json::Value::String(s)) => s,
        other => unreachable!("not a unit enum: {other:?}"),
    }
}

fn parse<T: DeserializeOwned>(s: String) -> StoreResult<T> {
    serde_json::from_value(serde_json::Value::String(s.clone()))
        .map_err(|e| StoreError::Corrupt(format!("instrument field {s:?}: {e}")))
}

fn date(s: &str) -> StoreResult<NaiveDate> {
    NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .map_err(|e| StoreError::Corrupt(format!("instrument expiry {s:?}: {e}")))
}

/// One stored row, before its fields are checked.
struct Raw {
    exchange: String,
    symbol: String,
    name: String,
    exchange_token: String,
    isin: Option<String>,
    kind: String,
    expiry: Option<String>,
    strike: Option<String>,
    option_type: Option<String>,
    lot_size: u32,
    tick_size: String,
    nuvama_token: Option<String>,
    dhan_security_id: Option<String>,
}

impl Raw {
    fn read(r: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            exchange: r.get(0)?,
            symbol: r.get(1)?,
            name: r.get(2)?,
            exchange_token: r.get(3)?,
            isin: r.get(4)?,
            kind: r.get(5)?,
            expiry: r.get(6)?,
            strike: r.get(7)?,
            option_type: r.get(8)?,
            lot_size: r.get(9)?,
            tick_size: r.get(10)?,
            nuvama_token: r.get(11)?,
            dhan_security_id: r.get(12)?,
        })
    }

    fn instrument(self) -> StoreResult<Instrument> {
        Ok(Instrument {
            key: InstrumentKey::new(parse(self.exchange)?, self.symbol),
            name: self.name,
            exchange_token: self.exchange_token,
            isin: self.isin,
            kind: parse(self.kind)?,
            expiry: self.expiry.as_deref().map(date).transpose()?,
            strike: self.strike.as_deref().map(decimal).transpose()?,
            option_type: self.option_type.map(parse).transpose()?,
            lot_size: self.lot_size,
            tick_size: decimal(&self.tick_size)?,
            nuvama_token: self.nuvama_token,
            dhan_security_id: self.dhan_security_id,
        })
    }
}

impl Store {
    /// Replaces the whole symbol master and its download time in one
    /// transaction: a failure leaves the old copy in place.
    pub fn replace_instruments(
        &self,
        rows: &[Instrument],
        downloaded_at: DateTime<Utc>,
    ) -> StoreResult<()> {
        self.with_conn(|c| {
            let tx = c.transaction()?;
            tx.execute("DELETE FROM instruments", [])?;
            {
                let mut ins = tx.prepare(
                    "INSERT INTO instruments (exchange, symbol, name, exchange_token, isin, kind,
                        expiry, strike, option_type, lot_size, tick_size, nuvama_token,
                        dhan_security_id)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                )?;
                for i in rows {
                    ins.execute(params![
                        code(&i.key.exchange),
                        i.key.symbol,
                        i.name,
                        i.exchange_token,
                        i.isin,
                        code(&i.kind),
                        i.expiry.map(|d| d.format("%Y-%m-%d").to_string()),
                        i.strike.map(|s| s.to_string()),
                        i.option_type.as_ref().map(code),
                        i.lot_size,
                        i.tick_size.to_string(),
                        i.nuvama_token,
                        i.dhan_security_id,
                    ])?;
                }
            }
            tx.execute(
                "INSERT INTO symbol_master (id, downloaded_at) VALUES (1, ?1)
                 ON CONFLICT (id) DO UPDATE SET downloaded_at = excluded.downloaded_at",
                [to_ms(downloaded_at)],
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    /// The stored symbol master and when it was downloaded; empty and
    /// `None` before the first download.
    pub fn load_instruments(&self) -> StoreResult<(Vec<Instrument>, Option<DateTime<Utc>>)> {
        self.with_conn(|c| {
            let at: Option<i64> = c
                .query_row(
                    "SELECT downloaded_at FROM symbol_master WHERE id = 1",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            let mut q = c.prepare(
                "SELECT exchange, symbol, name, exchange_token, isin, kind, expiry, strike,
                        option_type, lot_size, tick_size, nuvama_token, dhan_security_id
                 FROM instruments",
            )?;
            let rows = q
                .query_map([], Raw::read)?
                .map(|r| r?.instrument())
                .collect::<StoreResult<Vec<_>>>()?;
            Ok((rows, at.map(from_ms).transpose()?))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prism_core::{Exchange, InstrumentKind, OptionType};
    use rust_decimal_macros::dec;

    fn option() -> Instrument {
        Instrument {
            key: InstrumentKey::new(Exchange::Nfo, "NIFTY29DEC2624000CE"),
            name: "NIFTY".into(),
            exchange_token: "71501".into(),
            isin: None,
            kind: InstrumentKind::Option,
            expiry: NaiveDate::from_ymd_opt(2026, 12, 29),
            strike: Some(dec!(24000)),
            option_type: Some(OptionType::Call),
            lot_size: 65,
            tick_size: dec!(0.05),
            nuvama_token: Some("71501_NFO".into()),
            dhan_security_id: Some("71501".into()),
        }
    }

    fn index() -> Instrument {
        Instrument {
            key: InstrumentKey::new(Exchange::NseIndex, "NIFTY"),
            name: "Nifty 50".into(),
            exchange_token: "-29".into(),
            isin: None,
            kind: InstrumentKind::Index,
            expiry: None,
            strike: None,
            option_type: None,
            lot_size: 1,
            tick_size: dec!(0.05),
            nuvama_token: Some("-29".into()),
            dhan_security_id: None,
        }
    }

    #[test]
    fn round_trips_and_replaces_whole() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(store.load_instruments().unwrap(), (vec![], None));

        let at = DateTime::parse_from_rfc3339("2026-12-21T02:31:00Z")
            .unwrap()
            .into();
        store.replace_instruments(&[option(), index()], at).unwrap();
        let (mut rows, when) = store.load_instruments().unwrap();
        rows.sort_by_key(|i| i.key.to_string());
        assert_eq!(rows, vec![option(), index()]);
        assert_eq!(when, Some(at));

        let later = at + chrono::Duration::days(1);
        store.replace_instruments(&[index()], later).unwrap();
        assert_eq!(
            store.load_instruments().unwrap(),
            (vec![index()], Some(later))
        );
    }

    #[test]
    fn a_failed_replace_keeps_the_old_copy() {
        let store = Store::open_in_memory().unwrap();
        let at = DateTime::parse_from_rfc3339("2026-12-21T02:31:00Z")
            .unwrap()
            .into();
        store.replace_instruments(&[index()], at).unwrap();
        // The same key twice breaks the primary key half way through.
        let err = store.replace_instruments(&[option(), option()], at + chrono::Duration::days(1));
        assert!(err.is_err());
        assert_eq!(store.load_instruments().unwrap(), (vec![index()], Some(at)));
    }
}
