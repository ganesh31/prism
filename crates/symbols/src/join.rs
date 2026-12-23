//! Joining the two brokers' rows on exchange plus exchange token.

use crate::{SymbolError, UNDERLYINGS};
use prism_core::{Exchange, Instrument, InstrumentKey, InstrumentKind};
use std::collections::{BTreeSet, HashMap, HashSet};

/// A field the two files disagree on for one contract. Dhan's value is
/// kept for lot and tick size (Dhan takes the orders). A disagreement on
/// which contract it is (the symbol for one token, or the token for one
/// symbol) quarantines it: Nuvama's row is kept without Dhan's id, so it
/// is `data_only` and no order can reach a contract other than the one
/// named. See [`Mismatch::outcome`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mismatch {
    pub key: InstrumentKey,
    pub field: &'static str,
    pub nuvama: String,
    pub dhan: String,
}

impl Mismatch {
    /// What the join did about it, for the log.
    pub fn outcome(&self) -> &'static str {
        match self.field {
            "lot size" | "tick size" => "using Dhan's value",
            _ => "kept data only or left out, so it cannot be ordered",
        }
    }
}

/// Refuses a file that is missing a whole segment, so a broken download
/// never replaces the stored table: Nuvama must list NSE equity, both
/// indices, and futures and options on each underlying; Dhan the same
/// without the indices. A contract missing from a file that has its
/// segment is a real delisting and is kept out.
pub fn complete(nuvama: &[Instrument], dhan: &[Instrument]) -> Result<(), SymbolError> {
    let has = |rows: &[Instrument], kind, underlying: Option<&str>| {
        rows.iter().any(|i| {
            i.kind == kind
                && underlying.is_none_or(|u| match kind {
                    InstrumentKind::Index => i.key.symbol == u,
                    _ => i.name == u,
                })
        })
    };
    let mut needs: Vec<(&'static str, &[Instrument], InstrumentKind, Option<&str>)> = vec![
        ("Nuvama contract file", nuvama, InstrumentKind::Equity, None),
        ("Dhan scrip master", dhan, InstrumentKind::Equity, None),
    ];
    for u in UNDERLYINGS {
        needs.push((
            "Nuvama contract file",
            nuvama,
            InstrumentKind::Index,
            Some(u),
        ));
        for (what, rows) in [
            ("Nuvama contract file", nuvama),
            ("Dhan scrip master", dhan),
        ] {
            needs.push((what, rows, InstrumentKind::Future, Some(u)));
            needs.push((what, rows, InstrumentKind::Option, Some(u)));
        }
    }
    for (what, rows, kind, underlying) in needs {
        if !has(rows, kind, underlying) {
            return Err(SymbolError::Format {
                what,
                reason: format!(
                    "no {kind:?} rows{}; keeping the stored table",
                    underlying.map(|u| format!(" for {u}")).unwrap_or_default()
                ),
            });
        }
    }
    Ok(())
}

/// What each side lists under one key: Nuvama's names, then Dhan's.
type Sides<'a> = [BTreeSet<&'a str>; 2];

/// The contracts whose identity the two files, taken together, leave
/// unclear: one symbol under several tokens, or one token under several
/// symbols. Found on the full lists, before any row is matched or dropped.
#[derive(Default)]
struct Conflicts {
    symbols: HashSet<InstrumentKey>,
    tokens: HashSet<(Exchange, String)>,
    mismatches: Vec<Mismatch>,
}

impl Conflicts {
    fn find(nuvama: &[Instrument], dhan: &[Instrument]) -> Self {
        let mut by_symbol: HashMap<(Exchange, &str), Sides> = HashMap::new();
        let mut by_token: HashMap<(Exchange, &str), Sides> = HashMap::new();
        for (side, rows) in [nuvama, dhan].into_iter().enumerate() {
            for i in rows.iter().filter(|i| i.kind != InstrumentKind::Index) {
                let exchange = i.key.exchange;
                let (symbol, token) = (i.key.symbol.as_str(), i.exchange_token.as_str());
                by_symbol.entry((exchange, symbol)).or_default()[side].insert(token);
                by_token.entry((exchange, token)).or_default()[side].insert(symbol);
            }
        }
        let unclear = |[n, d]: &Sides| n.union(d).count() > 1;
        let list = |names: &BTreeSet<&str>| names.iter().copied().collect::<Vec<_>>().join(", ");
        let mut found = Self::default();
        for ((exchange, symbol), sides) in by_symbol {
            if unclear(&sides) {
                let key = InstrumentKey::new(exchange, symbol);
                found.symbols.insert(key.clone());
                found.mismatches.push(Mismatch {
                    key,
                    field: "exchange token",
                    nuvama: list(&sides[0]),
                    dhan: list(&sides[1]),
                });
            }
        }
        for ((exchange, token), sides) in by_token {
            if unclear(&sides)
                && let Some(symbol) = sides.iter().flatten().next()
            {
                found.tokens.insert((exchange, token.to_owned()));
                found.mismatches.push(Mismatch {
                    key: InstrumentKey::new(exchange, *symbol),
                    field: "symbol",
                    nuvama: list(&sides[0]),
                    dhan: list(&sides[1]),
                });
            }
        }
        // Sorted so the log does not depend on hash order.
        found
            .mismatches
            .sort_by_key(|m| (m.key.to_string(), m.field));
        found
    }

    fn involve(&self, i: &Instrument) -> bool {
        self.symbols.contains(&i.key)
            || self
                .tokens
                .contains(&(i.key.exchange, i.exchange_token.clone()))
    }
}

/// One row per contract: rows on both sides merged, the rest kept and
/// flagged by which id is missing (see [`Instrument::availability`]).
/// Indices are never joined: Nuvama's index tokens are its own.
///
/// Rows in an identity conflict are found first, across both files, so a
/// row that does match on token is quarantined too: no Dhan id is
/// attached, and Dhan's own rows in the conflict are left out.
pub fn join(nuvama: Vec<Instrument>, dhan: Vec<Instrument>) -> (Vec<Instrument>, Vec<Mismatch>) {
    let conflicts = Conflicts::find(&nuvama, &dhan);
    let mut by_token: HashMap<(Exchange, String), Instrument> = dhan
        .into_iter()
        .filter(|d| !conflicts.involve(d))
        .map(|d| ((d.key.exchange, d.exchange_token.clone()), d))
        .collect();
    let mut out = Vec::with_capacity(nuvama.len() + by_token.len());
    let mut mismatches = conflicts.mismatches.clone();
    for mut n in nuvama {
        // A match here names the same contract: had the symbols differed,
        // the token would be in conflict.
        if n.kind != InstrumentKind::Index
            && !conflicts.involve(&n)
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
    // Repeats of one symbol: keep the first, as OpenAlgo.
    let mut seen: HashSet<InstrumentKey> = HashSet::with_capacity(out.len());
    out.retain(|i| seen.insert(i.key.clone()));
    (out, mismatches)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{dhan, nuvama};
    use prism_core::Availability;
    use rust_decimal_macros::dec;

    fn sides() -> (Vec<Instrument>, Vec<Instrument>) {
        (
            nuvama::parse(&include_bytes!("../../../testdata/symbols/nuvama_instruments.csv")[..])
                .unwrap(),
            dhan::parse(&include_bytes!("../../../testdata/symbols/dhan_scrip_master.csv")[..])
                .unwrap(),
        )
    }

    pub(crate) fn joined() -> (Vec<Instrument>, Vec<Mismatch>) {
        let (n, d) = sides();
        join(n, d)
    }

    #[test]
    fn a_file_missing_a_segment_is_refused() {
        let (n, d) = sides();
        assert!(complete(&n, &d).is_ok());
        // Dhan's file without its NFO rows: refused, not read as delistings.
        let eq_only: Vec<_> = d
            .iter()
            .filter(|i| i.key.exchange == Exchange::Nse)
            .cloned()
            .collect();
        let err = complete(&n, &eq_only).unwrap_err().to_string();
        assert!(err.contains("Dhan scrip master"), "{err}");
        // Nuvama's without BANKNIFTY options.
        let no_bank_opts: Vec<_> = n
            .iter()
            .filter(|i| !(i.name == "BANKNIFTY" && i.kind == InstrumentKind::Option))
            .cloned()
            .collect();
        let err = complete(&no_bank_opts, &d).unwrap_err().to_string();
        assert!(err.contains("Option rows for BANKNIFTY"), "{err}");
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
    fn one_token_with_two_symbols_is_kept_data_only() {
        let (rows, _) = joined();
        let fut = get(&rows, Exchange::Nfo, "NIFTY29DEC26FUT").clone();
        let mut nuv = fut.clone();
        nuv.dhan_security_id = None;
        let mut dh = fut;
        dh.nuvama_token = None;
        dh.key.symbol = "NIFTY26JAN27FUT".into();
        let (rows, mismatches) = join(vec![nuv], vec![dh]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].key.symbol, "NIFTY29DEC26FUT");
        assert_eq!(rows[0].dhan_security_id, None);
        assert_eq!(rows[0].availability(), Availability::DataOnly);
        assert_eq!(mismatches.len(), 1);
        assert_eq!(mismatches[0].field, "symbol");
        assert!(mismatches[0].outcome().contains("data only"));
    }

    #[test]
    fn one_symbol_with_two_tokens_is_flagged_not_dropped_silently() {
        let (rows, _) = joined();
        let infy = get(&rows, Exchange::Nse, "INFY").clone();
        let mut nuv = infy.clone();
        nuv.dhan_security_id = None;
        let mut dh = infy;
        dh.nuvama_token = None;
        dh.exchange_token = "99999".into();
        let (rows, mismatches) = join(vec![nuv], vec![dh]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].availability(), Availability::DataOnly);
        assert_eq!(mismatches.len(), 1);
        let m = &mismatches[0];
        assert_eq!(m.field, "exchange token");
        assert_eq!((m.nuvama.as_str(), m.dhan.as_str()), ("1594", "99999"));
        assert!(m.outcome().contains("data only"));
    }

    #[test]
    fn a_matching_row_is_quarantined_when_another_token_conflicts() {
        let (rows, _) = joined();
        let infy = get(&rows, Exchange::Nse, "INFY").clone();
        let mut nuv = infy.clone();
        nuv.dhan_security_id = None;
        let mut same = infy;
        same.nuvama_token = None;
        let mut other = same.clone();
        other.exchange_token = "99999".into();
        other.dhan_security_id = Some("99999".into());
        // The same answer whichever Dhan row comes first.
        for dhan in [
            vec![same.clone(), other.clone()],
            vec![other.clone(), same.clone()],
        ] {
            let (rows, mismatches) = join(vec![nuv.clone()], dhan);
            assert_eq!(rows, [nuv.clone()]);
            assert_eq!(rows[0].availability(), Availability::DataOnly);
            assert_eq!(mismatches.len(), 1);
            assert_eq!(mismatches[0].field, "exchange token");
            assert_eq!(mismatches[0].dhan, "1594, 99999");
        }
        // Dhan alone listing it twice: neither id can be trusted.
        let (rows, mismatches) = join(vec![], vec![same, other]);
        assert!(rows.is_empty());
        assert_eq!(mismatches.len(), 1);
    }

    #[test]
    fn a_matching_row_is_quarantined_when_its_token_has_another_name() {
        let (rows, _) = joined();
        let infy = get(&rows, Exchange::Nse, "INFY").clone();
        let mut nuv = infy.clone();
        nuv.dhan_security_id = None;
        let mut same = infy;
        same.nuvama_token = None;
        let mut other = same.clone();
        other.key.symbol = "OTHER".into();
        // Dhan names the token twice: the same answer in either order.
        for dhan in [
            vec![same.clone(), other.clone()],
            vec![other.clone(), same.clone()],
        ] {
            let (rows, mismatches) = join(vec![nuv.clone()], dhan);
            assert_eq!(rows, [nuv.clone()]);
            assert_eq!(rows[0].availability(), Availability::DataOnly);
            assert_eq!(mismatches.len(), 1);
            assert_eq!(mismatches[0].field, "symbol");
            assert_eq!(mismatches[0].dhan, "INFY, OTHER");
        }
        // Nuvama names it twice: both rows stay, neither can be ordered.
        let mut nuv_other = nuv.clone();
        nuv_other.key.symbol = "OTHER".into();
        let (rows, mismatches) = join(vec![nuv_other, nuv], vec![same.clone()]);
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter()
                .all(|i| i.availability() == Availability::DataOnly)
        );
        assert_eq!(mismatches.len(), 1);
        // Only Dhan lists it: neither name can be trusted.
        let (rows, mismatches) = join(vec![], vec![same, other]);
        assert!(rows.is_empty());
        assert_eq!(mismatches.len(), 1);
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
