//! The loaded symbol master: lookup and search, and the shared handle.

use chrono::{NaiveDate, Utc};
use prism_broker::{SymbolMap, Tradability};
use prism_core::{Exchange, Instrument, InstrumentKey, NotTradable, ist_date};
use std::collections::HashMap;
use std::sync::{Arc, PoisonError, RwLock};

/// Uppercase with spaces, dashes and dots taken out: how queries and
/// symbols are compared.
fn squash(s: &str) -> String {
    s.chars()
        .filter(|c| !matches!(c, ' ' | '-' | '.' | '&'))
        .flat_map(char::to_uppercase)
        .collect()
}

struct Entry {
    instrument: Instrument,
    symbol: String,
    name: String,
    /// The name's words, each squashed, for word-prefix matches.
    words: Vec<String>,
}

/// One loaded copy of the symbol master. Replaced whole on refresh.
#[derive(Default)]
pub struct SymbolMaster {
    entries: Vec<Entry>,
    by_key: HashMap<InstrumentKey, usize>,
}

impl SymbolMaster {
    pub fn new(rows: Vec<Instrument>) -> Self {
        let mut by_key = HashMap::with_capacity(rows.len());
        let mut entries = Vec::with_capacity(rows.len());
        for instrument in rows {
            if by_key.contains_key(&instrument.key) {
                continue;
            }
            by_key.insert(instrument.key.clone(), entries.len());
            entries.push(Entry {
                symbol: squash(&instrument.key.symbol),
                name: squash(&instrument.name),
                words: instrument.name.split_whitespace().map(squash).collect(),
                instrument,
            });
        }
        Self { entries, by_key }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn get(&self, key: &InstrumentKey) -> Option<&Instrument> {
        self.by_key.get(key).map(|&i| &self.entries[i].instrument)
    }

    pub fn instruments(&self) -> impl Iterator<Item = &Instrument> {
        self.entries.iter().map(|e| &e.instrument)
    }

    /// Instruments matching `query`, best first: exact symbol; contracts
    /// on that underlying (name equal to the query, so `NIFTY` lists NIFTY
    /// futures and options before NIFTYBEES); other symbol prefixes; name
    /// prefix; symbol contains, or holds each word of the query in order
    /// (`nifty 26000 ce`); then the query's letters in order within the
    /// symbol or the name. Ties go index, equity, future, option, then
    /// nearest expiry and lowest strike. Contracts past expiry on `today`
    /// are left out.
    pub fn search(
        &self,
        query: &str,
        exchange: Option<Exchange>,
        limit: usize,
        today: NaiveDate,
    ) -> Vec<&Instrument> {
        let q = squash(query);
        let words: Vec<String> = query.split_whitespace().map(squash).collect();
        if q.is_empty() || limit == 0 {
            return Vec::new();
        }
        let mut hits: Vec<(u8, &Entry)> = self
            .entries
            .iter()
            .filter(|e| exchange.is_none_or(|x| e.instrument.key.exchange == x))
            .filter(|e| !e.instrument.is_expired(today))
            .filter_map(|e| rank(e, &q, &words).map(|r| (r, e)))
            .collect();
        hits.sort_by(|(ra, a), (rb, b)| {
            let (a, b) = (&a.instrument, &b.instrument);
            ra.cmp(rb)
                .then(a.kind.cmp(&b.kind))
                .then(a.expiry.cmp(&b.expiry))
                .then(a.strike.cmp(&b.strike))
                .then(a.key.symbol.len().cmp(&b.key.symbol.len()))
                .then(a.key.symbol.cmp(&b.key.symbol))
        });
        hits.into_iter()
            .take(limit)
            .map(|(_, e)| &e.instrument)
            .collect()
    }
}

fn rank(e: &Entry, q: &str, words: &[String]) -> Option<u8> {
    if e.symbol == q {
        Some(0)
    } else if e.symbol.starts_with(q) && e.name == q {
        Some(1)
    } else if e.symbol.starts_with(q) {
        Some(2)
    } else if e.name.starts_with(q) || e.words.iter().any(|w| w.starts_with(q)) {
        Some(3)
    } else if e.symbol.contains(q) || (words.len() > 1 && words_in_order(&e.symbol, words)) {
        Some(4)
    } else if q.len() >= 2 && (in_order(&e.symbol, q) || in_order(&e.name, q)) {
        Some(5)
    } else {
        None
    }
}

/// Each word appears in `s`, one after another.
fn words_in_order(s: &str, words: &[String]) -> bool {
    let mut rest = s;
    words.iter().all(|w| match rest.find(w.as_str()) {
        Some(at) => {
            rest = &rest[at + w.len()..];
            true
        }
        None => false,
    })
}

/// Every character of `q` appears in `s`, in order.
fn in_order(s: &str, q: &str) -> bool {
    let mut it = s.chars();
    q.chars().all(|c| it.any(|x| x == c))
}

/// The engine's shared symbol master. Cheap to clone; a refresh swaps in a
/// whole new copy, so a reader never sees half of one.
#[derive(Clone, Default)]
pub struct Symbols {
    current: Arc<RwLock<Arc<SymbolMaster>>>,
}

impl Symbols {
    pub fn new(master: SymbolMaster) -> Self {
        Self {
            current: Arc::new(RwLock::new(Arc::new(master))),
        }
    }

    /// The copy in use now.
    pub fn current(&self) -> Arc<SymbolMaster> {
        self.current
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn nuvama_tokens(&self) -> NuvamaTokens {
        NuvamaTokens(self.clone())
    }

    pub fn replace(&self, master: SymbolMaster) {
        *self.current.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(master);
    }

    /// Whether an order for `key` may be placed on `today` (IST). An NFO
    /// contract a refresh dropped because it expired is still `Expired`:
    /// its symbol names its expiry. Before the first download there is no
    /// table to have dropped it from, so everything is `Unknown`.
    pub fn check(&self, key: &InstrumentKey, today: NaiveDate) -> Result<(), NotTradable> {
        let master = self.current();
        match master.get(key) {
            Some(i) => i.tradable(today),
            None if master.is_empty() => Err(NotTradable::Unknown),
            None => match crate::expiry_in_symbol(&key.symbol) {
                Some(e) if key.exchange == Exchange::Nfo && e < today => {
                    Err(NotTradable::Expired(e))
                }
                _ => Err(NotTradable::Unknown),
            },
        }
    }
}

impl Tradability for Symbols {
    fn tradable(&self, key: &InstrumentKey) -> Result<(), NotTradable> {
        self.check(key, ist_date(Utc::now()))
    }

    fn lot_size(&self, key: &InstrumentKey) -> Option<u32> {
        Some(self.current().get(key)?.lot_size)
    }
}

/// Dhan's security id for each tradable instrument.
impl SymbolMap for Symbols {
    fn broker_symbol(&self, key: &InstrumentKey) -> Option<String> {
        self.current().get(key)?.dhan_security_id.clone()
    }
}

/// Nuvama's streaming symbol for each instrument, indices included. Follows
/// each refresh of the [`Symbols`] it came from.
pub struct NuvamaTokens(Symbols);

impl SymbolMap for NuvamaTokens {
    fn broker_symbol(&self, key: &InstrumentKey) -> Option<String> {
        self.0.current().get(key)?.nuvama_token.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::join::tests::joined;
    use std::time::Instant;

    fn master() -> SymbolMaster {
        SymbolMaster::new(joined().0)
    }

    fn day(d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, d).unwrap()
    }

    fn found(m: &SymbolMaster, q: &str, ex: Option<Exchange>) -> Vec<String> {
        m.search(q, ex, 20, day(20))
            .iter()
            .map(|i| i.key.to_string())
            .collect()
    }

    #[test]
    fn search_finds_infy_and_nifty() {
        let m = master();
        assert_eq!(found(&m, "INFY", None), ["NSE:INFY"]);
        assert_eq!(found(&m, "infosys", None), ["NSE:INFY"]);
        // A typo still finds it through the name's letters.
        assert_eq!(found(&m, "INFSYS", None), ["NSE:INFY"]);
        assert_eq!(found(&m, "reliance ind", None), ["NSE:RELIANCE"]);
        assert_eq!(
            found(&m, "NIFTY", None),
            [
                "NSE_INDEX:NIFTY",
                "NFO:NIFTY29DEC26FUT",
                "NFO:NIFTY29DEC2624000CE",
                "NSE_INDEX:BANKNIFTY",
                "NFO:BANKNIFTY29DEC26FUT",
                "NFO:BANKNIFTY29DEC2655800PE",
            ]
        );
        assert_eq!(
            found(&m, "nifty 24000 ce", None),
            ["NFO:NIFTY29DEC2624000CE"]
        );
        assert_eq!(
            found(&m, "banknifty 55800", None),
            ["NFO:BANKNIFTY29DEC2655800PE"]
        );
        assert_eq!(found(&m, "NIFTY", Some(Exchange::NseIndex)).len(), 2);
        assert!(found(&m, "  ", None).is_empty());
    }

    #[test]
    fn contracts_on_the_underlying_come_before_lookalike_symbols() {
        let (mut rows, _) = joined();
        let mut etf = rows.iter().find(|i| i.key.symbol == "TCS").unwrap().clone();
        etf.key.symbol = "NIFTYBEES".into();
        etf.name = "NIP IND ETF NIFTY BEES".into();
        rows.push(etf);
        let m = SymbolMaster::new(rows);
        let hits = found(&m, "NIFTY", None);
        assert_eq!(
            hits[..3],
            [
                "NSE_INDEX:NIFTY",
                "NFO:NIFTY29DEC26FUT",
                "NFO:NIFTY29DEC2624000CE"
            ]
        );
        assert_eq!(hits[3], "NSE:NIFTYBEES");
    }

    #[test]
    fn whole_words_rank_above_scattered_letters() {
        let (mut rows, _) = joined();
        let mut near = rows
            .iter()
            .find(|i| i.key.symbol == "NIFTY29DEC2624000CE")
            .unwrap()
            .clone();
        near.key.symbol = "NIFTY22DEC2620000CE".into();
        near.expiry = NaiveDate::from_ymd_opt(2026, 12, 22);
        rows.push(near);
        let m = SymbolMaster::new(rows);
        // NIFTY22DEC2620000CE holds 2, 4, 0, 0, 0 in order but not "24000",
        // so the later expiry with the right strike comes first.
        assert_eq!(
            found(&m, "nifty 24000 ce", None)[0],
            "NFO:NIFTY29DEC2624000CE"
        );
    }

    #[test]
    fn search_leaves_out_expired_contracts() {
        let m = master();
        let after = m.search("NIFTY", Some(Exchange::Nfo), 20, day(30));
        assert!(after.is_empty());
    }

    #[test]
    fn an_expired_contract_is_rejected() {
        let s = Symbols::new(master());
        let fut = InstrumentKey::new(Exchange::Nfo, "NIFTY29DEC26FUT");
        assert_eq!(s.check(&fut, day(29)), Ok(()));
        assert_eq!(s.check(&fut, day(30)), Err(NotTradable::Expired(day(29))));
        let idx = InstrumentKey::new(Exchange::NseIndex, "NIFTY");
        assert_eq!(s.check(&idx, day(20)), Err(NotTradable::DataOnly));
        let none = InstrumentKey::new(Exchange::Nse, "NOSUCH");
        assert_eq!(s.check(&none, day(20)), Err(NotTradable::Unknown));
    }

    #[test]
    fn a_contract_keeps_its_lot_size_past_expiry() {
        let s = Symbols::new(master());
        let fut = InstrumentKey::new(Exchange::Nfo, "NIFTY29DEC26FUT");
        assert_eq!(s.lot_size(&fut), Some(65));
        let none = InstrumentKey::new(Exchange::Nfo, "NIFTY27NOV25FUT");
        assert_eq!(s.lot_size(&none), None);
    }

    #[test]
    fn a_contract_dropped_on_expiry_is_still_expired() {
        // After a refresh on 30 Dec the 29 Dec contracts are gone.
        let rows = joined().0.into_iter().filter(|i| !i.is_expired(day(30)));
        let s = Symbols::new(SymbolMaster::new(rows.collect()));
        let fut = InstrumentKey::new(Exchange::Nfo, "NIFTY29DEC26FUT");
        assert!(s.current().get(&fut).is_none());
        assert_eq!(s.check(&fut, day(30)), Err(NotTradable::Expired(day(29))));
        // A future date not in the table is unknown, and so is the same
        // symbol on another exchange.
        let later = InstrumentKey::new(Exchange::Nfo, "NIFTY26JAN27FUT");
        assert_eq!(s.check(&later, day(30)), Err(NotTradable::Unknown));
        let wrong = InstrumentKey::new(Exchange::Nse, "NIFTY29DEC26FUT");
        assert_eq!(s.check(&wrong, day(30)), Err(NotTradable::Unknown));
    }

    #[test]
    fn everything_is_unknown_before_the_first_download() {
        let s = Symbols::default();
        let fut = InstrumentKey::new(Exchange::Nfo, "NIFTY29DEC26FUT");
        assert_eq!(s.check(&fut, day(30)), Err(NotTradable::Unknown));
    }

    #[test]
    fn dhan_ids_come_from_the_master() {
        let s = Symbols::new(master());
        let infy = InstrumentKey::new(Exchange::Nse, "INFY");
        assert_eq!(s.broker_symbol(&infy).as_deref(), Some("1594"));
        assert_eq!(
            s.broker_symbol(&InstrumentKey::new(Exchange::Nse, "IWP")),
            None
        );
        s.replace(SymbolMaster::default());
        assert_eq!(s.broker_symbol(&infy), None);
    }

    #[test]
    fn search_is_fast_on_a_full_size_table() {
        // The real in-scope table is 9 681 rows (December 2026); search
        // 12 000. Best of three, so a busy CI runner's pause doesn't count.
        let base = joined().0;
        let mut rows = Vec::new();
        for n in 0..1100 {
            for i in &base {
                let mut i = i.clone();
                i.key.symbol = format!("{}{n}", i.key.symbol);
                rows.push(i);
            }
        }
        let m = SymbolMaster::new(rows);
        assert!(m.len() >= 12_000);
        let took = (0..3)
            .map(|_| {
                let start = Instant::now();
                let hits = m.search("NIFTY 24000", None, 20, day(20));
                assert_eq!(hits.len(), 20);
                start.elapsed()
            })
            .min()
            .unwrap();
        assert!(took.as_millis() < 50, "search took {took:?}");
    }
}
