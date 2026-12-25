//! The symbol master (docs/SPEC.md, Symbol master).
//!
//! One list of instruments in OpenAlgo's symbol format, each matched to its
//! id at both brokers: Nuvama's contract file supplies the data side and
//! Dhan's scrip master the order side, joined on exchange plus exchange
//! token. In scope: NSE EQ series, NIFTY and BANKNIFTY futures and options,
//! and the two indices (chartable only).
//!
//! [`Symbols`] is the engine's shared handle: the current [`SymbolMaster`],
//! swapped whole after each refresh, serving search, the Dhan security-id
//! map and the OMS's tradability check.

pub mod dhan;
mod download;
mod join;
mod master;
pub mod nuvama;
pub mod refresh;

pub use download::fetch;
pub use join::{Mismatch, complete, join};
pub use master::{NuvamaTokens, SymbolMaster, Symbols};

use chrono::NaiveDate;
use rust_decimal::Decimal;
use std::str::FromStr;

/// The underlyings whose F&O contracts are in scope.
pub const UNDERLYINGS: [&str; 2] = ["NIFTY", "BANKNIFTY"];

#[derive(Debug, thiserror::Error)]
pub enum SymbolError {
    #[error("download of {what} failed: {reason}")]
    Download { what: &'static str, reason: String },
    #[error("{what} could not be read: {reason}")]
    Format { what: &'static str, reason: String },
}

/// OpenAlgo's derivative symbol: `NIFTY29DEC26FUT`,
/// `NIFTY29DEC2624000CE`, strike written without trailing zeros.
pub(crate) fn derivative_symbol(
    underlying: &str,
    expiry: NaiveDate,
    option: Option<(Decimal, prism_core::OptionType)>,
) -> String {
    let date = expiry.format("%d%b%y").to_string().to_uppercase();
    match option {
        None => format!("{underlying}{date}FUT"),
        Some((strike, kind)) => format!("{underlying}{date}{}{}", strike.normalize(), kind.code()),
    }
}

/// The expiry an in-scope derivative symbol names, if it is one: the
/// inverse of [`derivative_symbol`], checked by building the symbol again.
/// A refresh drops expired contracts, so this is how an order for one is
/// still told it expired rather than that the symbol is unknown, across
/// refreshes and restarts, without keeping old rows.
pub(crate) fn expiry_in_symbol(symbol: &str) -> Option<NaiveDate> {
    let (underlying, rest) = UNDERLYINGS
        .iter()
        .find_map(|u| symbol.strip_prefix(u).map(|r| (*u, r)))?;
    let (date, tail) = (rest.get(..7)?, rest.get(7..)?);
    let expiry = NaiveDate::parse_from_str(date, "%d%b%y").ok()?;
    let option = match tail {
        "FUT" => None,
        _ => {
            let kind = match tail.get(tail.len().checked_sub(2)?..)? {
                "CE" => prism_core::OptionType::Call,
                "PE" => prism_core::OptionType::Put,
                _ => return None,
            };
            Some((Decimal::from_str(&tail[..tail.len() - 2]).ok()?, kind))
        }
    };
    (derivative_symbol(underlying, expiry, option) == symbol).then_some(expiry)
}

/// A decimal field, or `None` when blank.
pub(crate) fn decimal(field: &str) -> Option<Decimal> {
    let f = field.trim();
    if f.is_empty() {
        None
    } else {
        Decimal::from_str(f).ok()
    }
}

/// A whole, positive lot size such as `65` or `65.0`.
pub(crate) fn lot(field: &str) -> Option<u32> {
    let d = decimal(field)?;
    use rust_decimal::prelude::ToPrimitive;
    if d.fract().is_zero() && d > Decimal::ZERO {
        d.to_u32()
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prism_core::OptionType;
    use rust_decimal_macros::dec;

    #[test]
    fn symbols_follow_openalgo() {
        let d = NaiveDate::from_ymd_opt(2026, 12, 29).unwrap();
        assert_eq!(derivative_symbol("NIFTY", d, None), "NIFTY29DEC26FUT");
        assert_eq!(
            derivative_symbol("NIFTY", d, Some((dec!(24000.00000), OptionType::Call))),
            "NIFTY29DEC2624000CE"
        );
        assert_eq!(
            derivative_symbol("BANKNIFTY", d, Some((dec!(101.250), OptionType::Put))),
            "BANKNIFTY29DEC26101.25PE"
        );
    }

    #[test]
    fn the_expiry_is_read_back_from_a_symbol() {
        let d = NaiveDate::from_ymd_opt(2026, 12, 29);
        assert_eq!(expiry_in_symbol("NIFTY29DEC26FUT"), d);
        assert_eq!(expiry_in_symbol("NIFTY29DEC2624000CE"), d);
        assert_eq!(expiry_in_symbol("BANKNIFTY29DEC26101.25PE"), d);
        // Not one of ours, or not in the canonical form.
        assert_eq!(expiry_in_symbol("INFY"), None);
        assert_eq!(expiry_in_symbol("FINNIFTY29DEC26FUT"), None);
        assert_eq!(expiry_in_symbol("NIFTY29DEC26"), None);
        assert_eq!(expiry_in_symbol("NIFTY29DEC2624000.0CE"), None);
        assert_eq!(expiry_in_symbol("NIFTY31FEB27FUT"), None);
        assert_eq!(expiry_in_symbol("NIFTY29DEC26XX"), None);
    }

    #[test]
    fn lot_sizes_are_whole() {
        assert_eq!(lot("65.0"), Some(65));
        assert_eq!(lot("1"), Some(1));
        assert_eq!(lot("0"), None);
        assert_eq!(lot("1.5"), None);
        assert_eq!(lot(""), None);
    }
}
