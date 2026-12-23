//! Dhan's scrip master, the order side of the symbol master.
//!
//! Ported from OpenAlgo (https://github.com/marketcalls/openalgo, AGPL-3.0),
//! broker/dhan/database/master_contract_db.py at commit 701f303: the
//! columns, the segment rule and the tick size in paise.
//!
//! A security id is unique per segment, not per exchange: NSE carries
//! equity (`E`), F&O (`D`) and NSE's commodity book (`M`) under the same
//! `SEM_EXM_EXCH_ID`, so rows are chosen by segment. `SEM_TICK_SIZE` is in
//! paise for every tradable row. Indices are not read: they are data only.

use crate::{SymbolError, UNDERLYINGS, decimal, derivative_symbol, lot};
use chrono::NaiveDate;
use prism_core::{Exchange, Instrument, InstrumentKey, InstrumentKind, OptionType};
use rust_decimal::Decimal;
use serde::Deserialize;
use std::io::Read;

pub const URL: &str = "https://images.dhan.co/api-data/api-scrip-master.csv";

#[derive(Deserialize)]
#[allow(non_snake_case)]
struct Row {
    SEM_EXM_EXCH_ID: String,
    SEM_SEGMENT: String,
    SEM_SMST_SECURITY_ID: String,
    SEM_INSTRUMENT_NAME: String,
    SEM_TRADING_SYMBOL: String,
    SEM_LOT_UNITS: String,
    SEM_EXPIRY_DATE: String,
    SEM_STRIKE_PRICE: String,
    SEM_OPTION_TYPE: String,
    SEM_TICK_SIZE: String,
    SEM_SERIES: String,
    SM_SYMBOL_NAME: String,
}

/// The in-scope instruments in Dhan's CSV, each with its security id.
pub fn parse(csv: impl Read) -> Result<Vec<Instrument>, SymbolError> {
    let bad = |reason: String| SymbolError::Format {
        what: "Dhan scrip master",
        reason,
    };
    // One malformed row is skipped, not fatal; a file missing whole
    // segments is refused later by `complete`.
    let mut reader = csv::ReaderBuilder::new().flexible(true).from_reader(csv);
    let mut out = Vec::new();
    let mut skipped = 0usize;
    for row in reader.deserialize::<Row>() {
        let Ok(row) = row else {
            skipped += 1;
            continue;
        };
        match instrument(&row) {
            Some(Some(i)) => out.push(i),
            Some(None) => skipped += 1,
            None => {}
        }
    }
    if skipped > 0 {
        tracing::warn!(skipped, "skipped unreadable Dhan scrip master rows");
    }
    if !out.iter().any(|i| i.kind == InstrumentKind::Equity) {
        return Err(bad("no NSE equity rows".into()));
    }
    Ok(out)
}

/// `None` when out of scope; `Some(None)` when in scope but unreadable.
fn instrument(r: &Row) -> Option<Option<Instrument>> {
    if r.SEM_EXM_EXCH_ID.trim() != "NSE" {
        return None;
    }
    let id = r.SEM_SMST_SECURITY_ID.trim().to_owned();
    let trading = r.SEM_TRADING_SYMBOL.trim();
    let (key, name, kind, expiry, option) =
        match (r.SEM_SEGMENT.trim(), r.SEM_INSTRUMENT_NAME.trim()) {
            ("E", "EQUITY") if r.SEM_SERIES.trim() == "EQ" => (
                InstrumentKey::new(Exchange::Nse, trading),
                r.SM_SYMBOL_NAME.trim().to_owned(),
                InstrumentKind::Equity,
                None,
                None,
            ),
            ("D", inst @ ("FUTIDX" | "OPTIDX")) => {
                // NIFTY-Dec2026-FUT, NIFTY-Dec2026-24000-CE
                let underlying = trading.split('-').next().unwrap_or_default();
                if !UNDERLYINGS.contains(&underlying) {
                    return None;
                }
                let Some(expiry) = r
                    .SEM_EXPIRY_DATE
                    .get(..10)
                    .and_then(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
                else {
                    return Some(None);
                };
                let option = match (inst, r.SEM_OPTION_TYPE.trim()) {
                    ("FUTIDX", _) => None,
                    (_, "CE") => decimal(&r.SEM_STRIKE_PRICE).map(|s| (s, OptionType::Call)),
                    (_, "PE") => decimal(&r.SEM_STRIKE_PRICE).map(|s| (s, OptionType::Put)),
                    _ => return Some(None),
                };
                if inst == "OPTIDX" && option.is_none() {
                    return Some(None);
                }
                let kind = if option.is_some() {
                    InstrumentKind::Option
                } else {
                    InstrumentKind::Future
                };
                (
                    InstrumentKey::new(
                        Exchange::Nfo,
                        derivative_symbol(underlying, expiry, option),
                    ),
                    underlying.to_owned(),
                    kind,
                    Some(expiry),
                    option,
                )
            }
            _ => return None,
        };
    let (Some(lot_size), Some(paise)) = (lot(&r.SEM_LOT_UNITS), decimal(&r.SEM_TICK_SIZE)) else {
        return Some(None);
    };
    // Without a security id the row cannot be ordered or joined.
    if paise <= Decimal::ZERO || id.is_empty() {
        return Some(None);
    }
    Some(Some(Instrument {
        key,
        name,
        exchange_token: id.clone(),
        isin: None,
        kind,
        expiry,
        strike: option.map(|(s, _)| s.normalize()),
        option_type: option.map(|(_, k)| k),
        lot_size,
        tick_size: (paise / Decimal::ONE_HUNDRED).normalize(),
        nuvama_token: None,
        dhan_security_id: Some(id),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn sample() -> Vec<Instrument> {
        parse(&include_bytes!("../../../testdata/symbols/dhan_scrip_master.csv")[..]).unwrap()
    }

    #[test]
    fn keeps_only_what_is_in_scope() {
        let mut keys: Vec<String> = sample().iter().map(|i| i.key.to_string()).collect();
        keys.sort();
        // No BE series, no index, no commodity segment, no BSE.
        assert_eq!(
            keys,
            [
                "NFO:BANKNIFTY29DEC2655800PE",
                "NFO:BANKNIFTY29DEC26FUT",
                "NFO:NIFTY29DEC2624000CE",
                "NFO:NIFTY29DEC26FUT",
                "NSE:11NSETEST",
                "NSE:INFY",
                "NSE:RELIANCE",
                "NSE:TCS",
            ]
        );
    }

    #[test]
    fn a_malformed_row_is_skipped() {
        let file = include_str!("../../../testdata/symbols/dhan_scrip_master.csv");
        let (header, rows) = file.split_once('\n').unwrap();
        // Too few columns, and a stray quote mid-field.
        let csv = format!("{header}\nMCX,M,1,FUTCOM,bro\"ken\n{rows}");
        assert_eq!(parse(csv.as_bytes()).unwrap().len(), sample().len());
    }

    #[test]
    fn a_row_without_a_security_id_is_skipped() {
        let file = include_str!("../../../testdata/symbols/dhan_scrip_master.csv");
        let csv = file.replace("NSE,E,1594,", "NSE,E, ,");
        assert_ne!(csv, file);
        let rows = parse(csv.as_bytes()).unwrap();
        assert_eq!(rows.len(), sample().len() - 1);
        assert!(rows.iter().all(|i| i.key.symbol != "INFY"));
    }

    #[test]
    fn tick_size_comes_in_paise() {
        let rows = sample();
        let fut = rows
            .iter()
            .find(|i| i.key.symbol == "BANKNIFTY29DEC26FUT")
            .unwrap();
        assert_eq!((fut.lot_size, fut.tick_size), (30, dec!(0.2)));
        assert_eq!(fut.dhan_security_id.as_deref(), Some("58872"));
        let infy = rows.iter().find(|i| i.key.symbol == "INFY").unwrap();
        assert_eq!((infy.lot_size, infy.tick_size), (1, dec!(0.1)));
        assert_eq!(infy.name, "INFOSYS LIMITED");
    }
}
