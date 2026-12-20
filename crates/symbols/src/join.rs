//! Joining the two brokers' rows on exchange plus exchange token.

use prism_core::{Exchange, Instrument, InstrumentKey, InstrumentKind};
use std::collections::{HashMap, HashSet};

/// A field the two files disagree on for one contract. Dhan's value is
/// kept for lot and tick size (Dhan takes the orders); Nuvama's for the
/// symbol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mismatch {
    pub key: InstrumentKey,
    pub field: &'static str,
    pub nuvama: String,
    pub dhan: String,
}

/// One row per contract: rows on both sides merged, the rest kept and
/// flagged by which id is missing (see [`Instrument::availability`]).
/// Indices are never joined: Nuvama's index tokens are its own.
pub fn join(nuvama: Vec<Instrument>, dhan: Vec<Instrument>) -> (Vec<Instrument>, Vec<Mismatch>) {
    let mut by_token: HashMap<(Exchange, String), Instrument> = dhan
        .into_iter()
        .map(|d| ((d.key.exchange, d.exchange_token.clone()), d))
        .collect();
    let mut out = Vec::with_capacity(nuvama.len() + by_token.len());
    let mut mismatches = Vec::new();
    for mut n in nuvama {
        if n.kind != InstrumentKind::Index
            && let Some(d) = by_token.remove(&(n.key.exchange, n.exchange_token.clone()))
        {
            let mut differ = |field, a: String, b: String| {
                if a != b {
                    mismatches.push(Mismatch {
                        key: n.key.clone(),
                        field,
                        nuvama: a,
                        dhan: b,
                    });
                }
            };
            differ("symbol", n.key.symbol.clone(), d.key.symbol.clone());
            differ("lot size", n.lot_size.to_string(), d.lot_size.to_string());
            differ(
                "tick size",
                n.tick_size.to_string(),
                d.tick_size.to_string(),
            );
            n.lot_size = d.lot_size;
            n.tick_size = d.tick_size;
            n.dhan_security_id = d.dhan_security_id;
            if n.name.is_empty() {
                n.name = d.name;
            }
        }
        out.push(n);
    }
    // Orders only, sorted so the result does not depend on hash order.
    let mut rest: Vec<Instrument> = by_token.into_values().collect();
    rest.sort_by_key(|a| a.key.to_string());
    out.extend(rest);
    // Two rows with one symbol on one exchange: keep the first, as OpenAlgo.
    let mut seen = HashSet::new();
    out.retain(|i| seen.insert(i.key.clone()));
    (out, mismatches)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{dhan, nuvama};
    use prism_core::Availability;
    use rust_decimal_macros::dec;

    pub(crate) fn joined() -> (Vec<Instrument>, Vec<Mismatch>) {
        join(
            nuvama::parse(&include_bytes!("../../../testdata/symbols/nuvama_instruments.csv")[..])
                .unwrap(),
            dhan::parse(&include_bytes!("../../../testdata/symbols/dhan_scrip_master.csv")[..])
                .unwrap(),
        )
    }

    fn get<'a>(rows: &'a [Instrument], ex: Exchange, sym: &str) -> &'a Instrument {
        rows.iter()
            .find(|i| i.key == InstrumentKey::new(ex, sym))
            .unwrap_or_else(|| panic!("{ex}:{sym} missing"))
    }

    #[test]
    fn joins_the_sample_files() {
        let (rows, mismatches) = joined();
        assert!(mismatches.is_empty(), "{mismatches:?}");
        assert_eq!(rows.len(), 11);
        let infy = get(&rows, Exchange::Nse, "INFY");
        assert_eq!(infy.availability(), Availability::Both);
        assert_eq!(infy.nuvama_token.as_deref(), Some("1594_NSE"));
        assert_eq!(infy.dhan_security_id.as_deref(), Some("1594"));
        assert_eq!(infy.isin.as_deref(), Some("INE009A01021"));
        // Nuvama only, Dhan only, and the indices.
        let flag = |ex, sym| get(&rows, ex, sym).availability();
        assert_eq!(flag(Exchange::Nse, "IWP"), Availability::DataOnly);
        assert_eq!(flag(Exchange::Nse, "11NSETEST"), Availability::OrdersOnly);
        assert_eq!(flag(Exchange::NseIndex, "NIFTY"), Availability::DataOnly);
        assert_eq!(
            flag(Exchange::NseIndex, "BANKNIFTY"),
            Availability::DataOnly
        );
    }

    #[test]
    fn lot_and_tick_size_for_five_known_contracts() {
        let (rows, _) = joined();
        let sizes = |ex, sym| {
            let i = get(&rows, ex, sym);
            (i.lot_size, i.tick_size)
        };
        assert_eq!(sizes(Exchange::Nse, "INFY"), (1, dec!(0.1)));
        assert_eq!(sizes(Exchange::Nfo, "NIFTY29DEC26FUT"), (65, dec!(0.1)));
        assert_eq!(sizes(Exchange::Nfo, "BANKNIFTY29DEC26FUT"), (30, dec!(0.2)));
        assert_eq!(
            sizes(Exchange::Nfo, "NIFTY29DEC2624000CE"),
            (65, dec!(0.05))
        );
        assert_eq!(
            sizes(Exchange::Nfo, "BANKNIFTY29DEC2655800PE"),
            (30, dec!(0.05))
        );
    }

    #[test]
    fn dhan_wins_on_lot_and_tick_size() {
        let (rows, _) = joined();
        let n = get(&rows, Exchange::Nfo, "NIFTY29DEC26FUT").clone();
        let mut nuv = n.clone();
        nuv.dhan_security_id = None;
        nuv.lot_size = 75;
        nuv.tick_size = dec!(0.05);
        let mut dh = n;
        dh.nuvama_token = None;
        let (rows, mismatches) = join(vec![nuv], vec![dh]);
        assert_eq!((rows[0].lot_size, rows[0].tick_size), (65, dec!(0.1)));
        let fields: Vec<_> = mismatches.iter().map(|m| m.field).collect();
        assert_eq!(fields, ["lot size", "tick size"]);
        assert_eq!(
            (mismatches[0].nuvama.as_str(), mismatches[0].dhan.as_str()),
            ("75", "65")
        );
    }
}
