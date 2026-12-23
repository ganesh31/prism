//! Nuvama's contract file, the data side of the symbol master.
//!
//! Ported from OpenAlgo (https://github.com/marketcalls/openalgo, AGPL-3.0),
//! broker/nuvama/database/master_contract_db.py and
//! broker/nuvama/mapping/exchange.py at commit 701f303: the file's columns,
//! the equity, index and derivative rules, and the index names.
//!
//! The file is public (no session needed): one CSV inside
//! `instruments.zip`. Equity rows carry the ISIN in `tradingsymbol` and the
//! exchange symbol in `symbolname`; tokens are `1594_NSE`; index rows have
//! bare negative tokens (`-29` for Nifty 50) and no tick or lot size;
//! futures have option type `XX`; expiry is `DD/MMM/YY`; NSE rows can
//! appear twice, identical.

use crate::{SymbolError, UNDERLYINGS, decimal, derivative_symbol, lot};
use chrono::NaiveDate;
use prism_core::{Exchange, Instrument, InstrumentKey, InstrumentKind, OptionType};
use rust_decimal::Decimal;
use serde::Deserialize;
use std::collections::HashSet;
use std::io::Read;

pub const URL: &str = "https://nc.nuvamawealth.com/app/toccontracts/instruments.zip";

/// The two indices in scope, as Nuvama names them and as OpenAlgo does.
const INDICES: [(&str, &str); 2] = [("Nifty 50", "NIFTY"), ("Nifty Bank", "BANKNIFTY")];

#[derive(Deserialize)]
struct Row {
    exchangetoken: String,
    tradingsymbol: String,
    symbolname: String,
    description: String,
    expiry: String,
    strikeprice: String,
    ticksize: String,
    lotsize: String,
    optiontype: String,
    series: String,
    assettype: String,
    exchange: String,
    isin: String,
}

/// The most the CSV inside the zip may unpack to. In December 2026 it was
/// 22 MB. The read stops at the cap whatever the zip's header claims, so a
/// zip bomb cannot use up the engine's memory.
pub const MAX_CSV: u64 = 256 * 1024 * 1024;

/// The CSV inside `instruments.zip`.
pub fn unzip(bytes: &[u8]) -> Result<Vec<u8>, SymbolError> {
    unzip_capped(bytes, MAX_CSV)
}

fn unzip_capped(bytes: &[u8], cap: u64) -> Result<Vec<u8>, SymbolError> {
    let bad = |reason: String| SymbolError::Format {
        what: "Nuvama contract file",
        reason,
    };
    let mut archive =
        zip::ZipArchive::new(std::io::Cursor::new(bytes)).map_err(|e| bad(e.to_string()))?;
    for i in 0..archive.len() {
        let mut file = archive.by_index(i).map_err(|e| bad(e.to_string()))?;
        let name = file.name().map_err(|e| bad(e.to_string()))?.to_lowercase();
        if name.ends_with(".csv") {
            let too_big = || bad(format!("the CSV unpacks to more than {} MiB", cap >> 20));
            if file.size() > cap {
                return Err(too_big());
            }
            let mut out = Vec::new();
            file.by_ref()
                .take(cap + 1)
                .read_to_end(&mut out)
                .map_err(|e| bad(e.to_string()))?;
            if out.len() as u64 > cap {
                return Err(too_big());
            }
            return Ok(out);
        }
    }
    Err(bad("no CSV inside the zip".into()))
}
/// The in-scope instruments in Nuvama's CSV, each with its Nuvama token.
pub fn parse(csv: impl Read) -> Result<Vec<Instrument>, SymbolError> {
    let bad = |reason: String| SymbolError::Format {
        what: "Nuvama contract file",
        reason,
    };
    // One malformed row (a stray quote, an extra column) is skipped, not
    // fatal; a file missing whole segments is refused later by `complete`.
    let mut reader = csv::ReaderBuilder::new().flexible(true).from_reader(csv);
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut skipped = 0usize;
    for row in reader.deserialize::<Row>() {
        let Ok(row) = row else {
            skipped += 1;
            continue;
        };
        match instrument(&row) {
            // NSE rows can appear twice, identical. Index tokens are bare
            // (`-29`), so the exchange is part of the key, and only rows in
            // scope are counted. A token repeated under another symbol is
            // not a repeat: both rows are kept for `join` to quarantine.
            Some(Ok(i)) => {
                if seen.insert((i.key.clone(), i.nuvama_token.clone())) {
                    out.push(i);
                }
            }
            Some(Err(())) => skipped += 1,
            None => {}
        }
    }
    if skipped > 0 {
        tracing::warn!(skipped, "skipped unreadable Nuvama contract rows");
    }
    if !out.iter().any(|i| i.kind == InstrumentKind::Equity) {
        return Err(bad("no NSE equity rows".into()));
    }
    Ok(out)
}

/// `None` when out of scope; `Some(Err)` when in scope but unreadable.
fn instrument(r: &Row) -> Option<Result<Instrument, ()>> {
    let token = r.exchangetoken.trim();
    let exchange_token = token.split('_').next().unwrap_or(token).to_owned();
    let base = |key, name: &str, kind| Instrument {
        key,
        name: name.trim().to_owned(),
        exchange_token: exchange_token.clone(),
        isin: None,
        kind,
        expiry: None,
        strike: None,
        option_type: None,
        lot_size: 1,
        tick_size: Decimal::ZERO,
        nuvama_token: Some(token.to_owned()),
        dhan_security_id: None,
    };
    match (r.exchange.trim(), r.assettype.trim()) {
        ("NSE", "EQUITY") if r.series.trim() == "EQ" => {
            let symbol = r.symbolname.trim();
            let mut i = base(
                InstrumentKey::new(Exchange::Nse, symbol),
                &r.description,
                InstrumentKind::Equity,
            );
            i.isin = Some(r.isin.trim().to_owned()).filter(|s| !s.is_empty());
            Some(sizes(i, r))
        }
        ("NSE", "INDEX") => {
            let (name, symbol) = INDICES.iter().find(|(n, _)| *n == r.tradingsymbol.trim())?;
            let mut i = base(
                InstrumentKey::new(Exchange::NseIndex, *symbol),
                name,
                InstrumentKind::Index,
            );
            // Index rows carry no tick size; OpenAlgo uses 0.05.
            i.tick_size = decimal(&r.ticksize)
                .filter(|t| *t > Decimal::ZERO)
                .unwrap_or(Decimal::new(5, 2));
            Some(Ok(i))
        }
        ("NFO", "FUTIDX" | "OPTIDX") if UNDERLYINGS.contains(&r.symbolname.trim()) => {
            Some(derivative(r, base).ok_or(()).and_then(|i| sizes(i, r)))
        }
        _ => None,
    }
}

fn derivative(
    r: &Row,
    base: impl Fn(InstrumentKey, &str, InstrumentKind) -> Instrument,
) -> Option<Instrument> {
    let underlying = r.symbolname.trim();
    let expiry = NaiveDate::parse_from_str(r.expiry.trim(), "%d/%b/%y").ok()?;
    let option = match r.optiontype.trim() {
        "XX" => None,
        "CE" => Some((decimal(&r.strikeprice)?, OptionType::Call)),
        "PE" => Some((decimal(&r.strikeprice)?, OptionType::Put)),
        _ => return None,
    };
    let symbol = derivative_symbol(underlying, expiry, option);
    let kind = if option.is_some() {
        InstrumentKind::Option
    } else {
        InstrumentKind::Future
    };
    let mut i = base(InstrumentKey::new(Exchange::Nfo, symbol), underlying, kind);
    i.expiry = Some(expiry);
    i.strike = option.map(|(s, _)| s.normalize());
    i.option_type = option.map(|(_, k)| k);
    Some(i)
}

/// Lot and tick size, both required for a tradable row.
fn sizes(mut i: Instrument, r: &Row) -> Result<Instrument, ()> {
    i.lot_size = lot(&r.lotsize).ok_or(())?;
    i.tick_size = decimal(&r.ticksize)
        .filter(|t| *t > Decimal::ZERO)
        .ok_or(())?
        .normalize();
    Ok(i)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zip_with_csv(len: usize) -> Vec<u8> {
        use std::io::Write;
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        w.start_file("instruments.csv", zip::write::SimpleFileOptions::default())
            .unwrap();
        w.write_all(&vec![b'a'; len]).unwrap();
        w.finish().unwrap().into_inner()
    }

    #[test]
    fn a_csv_past_the_cap_is_refused() {
        let zip = zip_with_csv(2048);
        assert_eq!(unzip_capped(&zip, 4096).unwrap().len(), 2048);
        assert_eq!(unzip_capped(&zip, 2048).unwrap().len(), 2048);
        let e = unzip_capped(&zip, 1024).unwrap_err().to_string();
        assert!(e.contains("unpacks to more than"), "{e}");
    }
    use rust_decimal_macros::dec;

    fn sample() -> Vec<Instrument> {
        parse(&include_bytes!("../../../testdata/symbols/nuvama_instruments.csv")[..]).unwrap()
    }

    fn get<'a>(rows: &'a [Instrument], ex: Exchange, sym: &str) -> &'a Instrument {
        rows.iter()
            .find(|i| i.key == InstrumentKey::new(ex, sym))
            .unwrap_or_else(|| panic!("{ex}:{sym} missing"))
    }

    #[test]
    fn keeps_only_what_is_in_scope() {
        let rows = sample();
        let mut keys: Vec<String> = rows.iter().map(|i| i.key.to_string()).collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "NFO:BANKNIFTY29DEC2655800PE",
                "NFO:BANKNIFTY29DEC26FUT",
                "NFO:NIFTY29DEC2624000CE",
                "NFO:NIFTY29DEC26FUT",
                "NSE:INFY",
                "NSE:IWP",
                "NSE:RELIANCE",
                "NSE:TCS",
                "NSE_INDEX:BANKNIFTY",
                "NSE_INDEX:NIFTY",
            ]
        );
    }

    #[test]
    fn reads_equity_rows() {
        let rows = sample();
        let infy = get(&rows, Exchange::Nse, "INFY");
        assert_eq!(infy.name, "INFOSYS LIMITED");
        assert_eq!(infy.exchange_token, "1594");
        assert_eq!(infy.nuvama_token.as_deref(), Some("1594_NSE"));
        assert_eq!(infy.isin.as_deref(), Some("INE009A01021"));
        assert_eq!((infy.lot_size, infy.tick_size), (1, dec!(0.1)));
    }

    #[test]
    fn reads_indices_and_derivatives() {
        let rows = sample();
        let nifty = get(&rows, Exchange::NseIndex, "NIFTY");
        assert_eq!(
            (nifty.name.as_str(), nifty.kind),
            ("Nifty 50", InstrumentKind::Index)
        );
        assert_eq!(nifty.nuvama_token.as_deref(), Some("-29"));
        assert_eq!(nifty.tick_size, dec!(0.05));

        let ce = get(&rows, Exchange::Nfo, "NIFTY29DEC2624000CE");
        assert_eq!(ce.expiry, NaiveDate::from_ymd_opt(2026, 12, 29));
        assert_eq!(ce.strike, Some(dec!(24000)));
        assert_eq!(ce.option_type, Some(OptionType::Call));
        assert_eq!((ce.lot_size, ce.tick_size), (65, dec!(0.05)));
        assert_eq!(ce.exchange_token, "71501");
    }

    #[test]
    fn a_bad_row_or_a_borrowed_token_drops_nothing_in_scope() {
        let file = include_str!("../../../testdata/symbols/nuvama_instruments.csv");
        let (header, rows) = file.split_once('\n').unwrap();
        // First a BSE index with Nifty 50's bare token, then a row with an
        // extra column and a stray quote mid-field, then the real file.
        let csv = format!(
            "{header}\n-29,SENSEX,SENSEX,SENSEX,,,,,,,INDEX,BSE,,,,,1,false,\n\
             1_MCX,X,Y\"Z,,,,,,,,FUTCOM,MCX,,,,,1,false,,extra\n{rows}"
        );
        let parsed = parse(csv.as_bytes()).unwrap();
        assert_eq!(parsed.len(), sample().len());
        assert!(
            parsed
                .iter()
                .any(|i| i.key.symbol == "NIFTY" && i.kind == InstrumentKind::Index)
        );
    }

    #[test]
    fn a_token_under_two_symbols_keeps_both_rows() {
        let file = include_str!("../../../testdata/symbols/nuvama_instruments.csv");
        let infy = file.lines().find(|l| l.starts_with("1594_NSE,")).unwrap();
        // One exact repeat, dropped, and one row with another symbol, kept.
        let other = infy.replace(",INFY,", ",OTHER,");
        assert_ne!(infy, other);
        let csv = format!("{}\n{infy}\n{other}\n", file.trim_end());
        let parsed = parse(csv.as_bytes()).unwrap();
        assert_eq!(parsed.len(), sample().len() + 1);
        assert_eq!(get(&parsed, Exchange::Nse, "OTHER").exchange_token, "1594");
    }

    #[test]
    fn a_file_without_equities_is_refused() {
        let csv = "exchangetoken,tradingsymbol,symbolname,description,expiry,strikeprice,ticksize,lotsize,optiontype,series,assettype,exchange,isin\n";
        assert!(parse(csv.as_bytes()).is_err());
    }
}
