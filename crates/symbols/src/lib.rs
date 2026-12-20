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
pub use master::{SymbolMaster, Symbols};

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
    fn lot_sizes_are_whole() {
        assert_eq!(lot("65.0"), Some(65));
        assert_eq!(lot("1"), Some(1));
        assert_eq!(lot("0"), None);
        assert_eq!(lot("1.5"), None);
        assert_eq!(lot(""), None);
    }
}
