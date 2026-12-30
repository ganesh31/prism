//! `GET` and `PUT /api/v1/watchlists`, and the lists Prism makes itself
//! (docs/SPEC.md, Desktop app and watchlists; Engine API).

use crate::orders::{Answer, Body, invalid, read_body};
use crate::{AppState, Shared, authorized, error, unauthorized};
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use chrono::NaiveDate;
use prism_broker_nuvama::{NIFTY_50, SessionId};
use prism_core::{Exchange, InstrumentKey, InstrumentKind, ist_date};
use prism_store::{MAX_SYMBOLS, Saved, Starter, Store, StoreResult, Watchlist, Watchlists};
use prism_symbols::SymbolMaster;
use serde::{Deserialize, de::IgnoredAny};
use serde_json::json;
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::time::{MissedTickBehavior, interval, sleep};

/// The lists' revision, without asking the database.
pub struct Revision(AtomicU64);

impl Revision {
    pub fn new(revision: u64) -> Self {
        Self(AtomicU64::new(revision))
    }

    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }

    /// Two saves may be noted in either order.
    fn note(&self, revision: u64) {
        self.0.fetch_max(revision, Ordering::Relaxed);
    }
}

/// The body of a `PUT`: every list, in order, and the revision it is based on.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    /// Checked by `read_body`; named so that it is not an unknown field.
    #[serde(rename = "apikey")]
    _apikey: Option<IgnoredAny>,
    revision: u64,
    lists: Vec<Row>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    /// Left out for a new list.
    id: Option<i64>,
    name: String,
    symbols: Vec<InstrumentKey>,
}

fn shown(all: &Watchlists) -> Answer {
    let row = |l: &Watchlist| json!({ "id": l.id, "name": l.name, "symbols": l.symbols });
    let data = json!({
        "revision": all.revision,
        "lists": all.lists.iter().map(row).collect::<Vec<_>>(),
    });
    let body = json!({ "status": "success", "data": data });
    (StatusCode::OK, Json(body))
}

/// Runs `f` where it may wait for the database.
async fn with_store<T: Send + 'static>(
    st: &AppState,
    f: impl FnOnce(&Store) -> StoreResult<T> + Send + 'static,
) -> Result<T, String> {
    let store = st.store.clone();
    match tokio::task::spawn_blocking(move || f(&store)).await {
        Ok(done) => done.map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    }
}

fn failed(why: String) -> Answer {
    error(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", why)
}

pub async fn read(State(st): State<Shared>, headers: HeaderMap) -> impl IntoResponse {
    if !authorized(&st, &headers, None) {
        return unauthorized();
    }
    match with_store(&st, Store::watchlists).await {
        Ok(all) => shown(&all),
        Err(e) => failed(e),
    }
}

pub async fn change(State(st): State<Shared>, headers: HeaderMap, body: Body) -> impl IntoResponse {
    let change: Change = match read_body(&st, &headers, body) {
        Ok(change) => change,
        Err(refused) => return refused,
    };
    let list = |row: Row| Watchlist {
        id: row.id,
        name: row.name,
        symbols: row.symbols,
    };
    let lists = change.lists.into_iter().map(list).collect();
    let save = move |store: &Store| store.save_watchlists(change.revision, lists);
    match with_store(&st, save).await {
        Ok(Saved::Yes(all)) => {
            st.watchlists.note(all.revision);
            shown(&all)
        }
        Ok(Saved::Changed) => error(
            StatusCode::CONFLICT,
            "watchlists_changed",
            "the watchlists have changed since you read them: read them again",
        ),
        Ok(Saved::Refused(why)) => invalid(why),
        Err(e) => failed(format!("watchlists not saved: {e}")),
    }
}

/// The futures on NIFTY and BANKNIFTY that expire next.
fn next_futures(master: &SymbolMaster, today: NaiveDate) -> Vec<InstrumentKey> {
    let next = |underlying: &str| {
        let on_it = |symbol: &str| {
            let expiry = symbol.strip_prefix(underlying);
            expiry.is_some_and(|e| e.starts_with(|c: char| c.is_ascii_digit()))
        };
        master
            .instruments()
            .filter(|i| i.kind == InstrumentKind::Future && i.key.exchange == Exchange::Nfo)
            .filter(|i| i.expiry.is_some() && !i.is_expired(today) && on_it(&i.key.symbol))
            .min_by_key(|i| i.expiry)
            .map(|i| i.key.clone())
    };
    ["NIFTY", "BANKNIFTY"]
        .into_iter()
        .filter_map(next)
        .collect()
}

/// The instruments with these Nuvama tokens, by symbol. An index can have
/// more stocks than a list holds for a while, after a demerger.
fn by_token(master: &SymbolMaster, tokens: &[String]) -> Vec<InstrumentKey> {
    let tokens: HashSet<_> = tokens.iter().map(String::as_str).collect();
    let mut found: Vec<_> = master
        .instruments()
        .filter(|i| i.key.exchange == Exchange::Nse)
        .filter(|i| {
            i.nuvama_token
                .as_deref()
                .is_some_and(|t| tokens.contains(t))
        })
        .map(|i| i.key.clone())
        .collect();
    if found.len() != tokens.len() || found.len() > MAX_SYMBOLS {
        tracing::warn!(
            stocks = tokens.len(),
            listed = found.len(),
            "not every NIFTY 50 stock goes into its watchlist"
        );
    }
    found.sort_by(|a, b| a.symbol.cmp(&b.symbol));
    found.truncate(MAX_SYMBOLS);
    found
}

/// Before a list the database did not take is tried again.
const RETRY: Duration = Duration::from_secs(60);

/// Whether the list is there now.
async fn add(
    st: &AppState,
    starter: Starter,
    name: &'static str,
    symbols: Vec<InstrumentKey>,
) -> bool {
    match with_store(st, move |store| store.add_starter(starter, name, symbols)).await {
        Ok(Some(revision)) => {
            st.watchlists.note(revision);
            tracing::info!(name, "watchlist made");
        }
        Ok(None) => {}
        Err(e) => {
            tracing::warn!(name, error = %e, "watchlist not made; trying again in a minute");
            return false;
        }
    }
    true
}

/// Makes the starter lists, once in the life of the database: "Futures" as
/// soon as there is a symbol master, "NIFTY 50" with the first Nuvama login
/// whose call for it works.
pub async fn add_starters(st: Shared) {
    let made = with_store(&st, |store| {
        let made = |starter| store.has_starter(starter);
        Ok((made(Starter::Futures)?, made(Starter::Nifty50)?))
    });
    let (mut futures, mut nifty) = made.await.unwrap_or_else(|e| {
        tracing::warn!(error = %e, "cannot read the watchlists");
        (true, true)
    });
    let mut asked: Option<SessionId> = None;
    let mut look = interval(Duration::from_secs(1));
    look.set_missed_tick_behavior(MissedTickBehavior::Delay);
    while !(futures && nifty) {
        look.tick().await;
        let master = st.symbols.current();
        if master.is_empty() {
            continue;
        }
        if !futures {
            let symbols = next_futures(&master, ist_date(chrono::Utc::now()));
            if !symbols.is_empty() {
                futures = add(&st, Starter::Futures, "Futures", symbols).await;
                if !futures {
                    sleep(RETRY).await;
                }
            }
        }
        let session = st.nuvama.session_id();
        if !nifty && session.is_some() && session != asked {
            asked = session;
            match st.nuvama.index_members(NIFTY_50).await {
                Ok(tokens) => {
                    let symbols = by_token(&master, &tokens);
                    if !symbols.is_empty() {
                        nifty = add(&st, Starter::Nifty50, "NIFTY 50", symbols).await;
                        if !nifty {
                            asked = None;
                            sleep(RETRY).await;
                        }
                    }
                }
                Err(e) => tracing::warn!(
                    error = %e,
                    "no NIFTY 50 watchlist yet; trying again at the next Nuvama login"
                ),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::orders::tests::{keyed, parsed, read as answered};
    use crate::tests::state;
    use crate::ws::tests::engine;
    use prism_core::Instrument;
    use prism_symbols::Symbols;
    use rust_decimal_macros::dec;
    use serde_json::Value;
    use std::sync::Arc;

    async fn put(st: &Shared, body: Value) -> (u16, Value) {
        let body = parsed(body).await;
        answered(change(State(st.clone()), keyed("key"), body).await).await
    }

    async fn get(st: &Shared) -> Value {
        let (status, body) = answered(read(State(st.clone()), keyed("key")).await).await;
        assert_eq!(status, 200);
        body["data"].clone()
    }

    #[tokio::test]
    async fn lists_are_saved_and_read_back() {
        let st = engine();
        assert_eq!(get(&st).await, json!({ "revision": 0, "lists": [] }));
        let infy = json!([{ "exchange": "NSE", "symbol": "INFY" }]);
        let lists = json!([{ "name": "IT", "symbols": infy }]);
        let (status, body) = put(&st, json!({ "revision": 0, "lists": lists })).await;
        assert_eq!(status, 200);
        let expected = json!({
            "revision": 1,
            "lists": [{ "id": 1, "name": "IT", "symbols": infy }],
        });
        assert_eq!(body["data"], expected);
        assert_eq!(get(&st).await, expected);
        assert_eq!(st.watchlists.get(), 1, "the status says so");
    }

    #[tokio::test]
    async fn a_save_can_be_refused() {
        let st = engine();
        let lists = |symbols: usize| {
            let key = |i| json!({ "exchange": "NSE", "symbol": format!("S{i}") });
            let symbols: Vec<_> = (0..symbols).map(key).collect();
            json!([{ "name": "Many", "symbols": symbols }])
        };
        for (body, expected, code, said) in [
            (
                json!({ "revision": 0, "lists": lists(51) }),
                400,
                "invalid_request",
                "50",
            ),
            (
                json!({ "lists": lists(1) }),
                400,
                "invalid_request",
                "revision",
            ),
            (
                json!({ "revision": 0, "lists": [], "list": 1 }),
                400,
                "invalid_request",
                "list",
            ),
            (
                json!({ "revision": 7, "lists": [] }),
                409,
                "watchlists_changed",
                "again",
            ),
        ] {
            let (status, body) = put(&st, body).await;
            assert_eq!((status, &body["code"]), (expected, &json!(code)));
            assert!(body["message"].as_str().unwrap().contains(said), "{body}");
        }
        assert_eq!(st.watchlists.get(), 0);
        let (status, _) = put(&st, json!({ "revision": 0, "lists": lists(50) })).await;
        assert_eq!(status, 200);
    }

    #[tokio::test]
    async fn the_key_is_checked() {
        let st = engine();
        let answer = read(State(st.clone()), HeaderMap::new()).await;
        assert_eq!(answer.into_response().status(), StatusCode::UNAUTHORIZED);
        let body = parsed(json!({ "revision": 0, "lists": [] })).await;
        let answer = change(State(st), HeaderMap::new(), body).await;
        assert_eq!(answer.into_response().status(), StatusCode::UNAUTHORIZED);
    }

    fn row(exchange: Exchange, symbol: &str, token: &str) -> Instrument {
        Instrument {
            key: InstrumentKey::new(exchange, symbol),
            name: symbol.into(),
            exchange_token: token.into(),
            isin: None,
            kind: InstrumentKind::Equity,
            expiry: None,
            strike: None,
            option_type: None,
            lot_size: 1,
            tick_size: dec!(0.05),
            nuvama_token: Some(token.into()),
            dhan_security_id: None,
        }
    }

    fn future(symbol: &str, expiry: &str) -> Instrument {
        Instrument {
            kind: InstrumentKind::Future,
            expiry: Some(expiry.parse().unwrap()),
            ..row(Exchange::Nfo, symbol, symbol)
        }
    }

    fn master() -> SymbolMaster {
        SymbolMaster::new(vec![
            future("NIFTY24FEB26FUT", "2026-02-24"),
            future("NIFTY27JAN26FUT", "2026-01-27"),
            future("NIFTY30DEC25FUT", "2025-12-30"),
            future("NIFTYNXT5020JAN26FUT", "2026-01-20"),
            future("BANKNIFTY27JAN26FUT", "2026-01-27"),
            row(Exchange::Nse, "TCS", "2_NSE"),
            row(Exchange::Nse, "INFY", "1_NSE"),
            row(Exchange::Nse, "IDEA", "3_NSE"),
        ])
    }

    fn symbols(keys: Vec<InstrumentKey>) -> Vec<String> {
        keys.into_iter().map(|k| k.symbol).collect()
    }

    #[test]
    fn the_next_futures_are_found() {
        let on = |day: &str| symbols(next_futures(&master(), day.parse().unwrap()));
        // A contract trades on its expiry day.
        assert_eq!(on("2025-12-30"), ["NIFTY30DEC25FUT", "BANKNIFTY27JAN26FUT"]);
        assert_eq!(on("2025-12-31"), ["NIFTY27JAN26FUT", "BANKNIFTY27JAN26FUT"]);
        assert_eq!(on("2027-01-01"), [""; 0]);
    }

    #[test]
    fn index_stocks_are_found_by_token() {
        let tokens = ["2_NSE", "1_NSE", "99_NSE"].map(str::to_owned);
        assert_eq!(symbols(by_token(&master(), &tokens)), ["INFY", "TCS"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_starter_the_database_did_not_take_is_tried_again() {
        let rows = vec![future("NIFTY27JAN99FUT", "2099-01-27")];
        let st = Arc::new(AppState {
            symbols: Symbols::new(SymbolMaster::new(rows)),
            ..state("key")
        });
        let sql = |sql: &'static str| st.store.with_conn(|c| Ok(c.execute_batch(sql)?)).unwrap();
        // Lists can be read, but not written.
        sql("CREATE TRIGGER full BEFORE INSERT ON watchlists
             BEGIN SELECT RAISE(ABORT, 'the disk is full'); END");
        let task = tokio::spawn(add_starters(st.clone()));
        tokio::time::sleep(Duration::from_secs(90)).await;
        assert_eq!(st.watchlists.get(), 0);
        assert!(!st.store.has_starter(Starter::Futures).unwrap());
        sql("DROP TRIGGER full");
        while st.watchlists.get() == 0 {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        assert_eq!(get(&st).await["lists"][0]["name"], "Futures");
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn futures_need_no_login_and_nifty_does() {
        // A contract that has not expired whenever this runs.
        let rows = vec![future("NIFTY27JAN99FUT", "2099-01-27")];
        let st = Arc::new(AppState {
            symbols: Symbols::default(),
            ..state("key")
        });
        let task = tokio::spawn(add_starters(st.clone()));
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(st.watchlists.get(), 0, "no symbol master yet");
        st.symbols.replace(SymbolMaster::new(rows));
        while st.watchlists.get() == 0 {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        let all = get(&st).await;
        assert_eq!(all["lists"][0]["name"], "Futures");
        assert_eq!(all["lists"].as_array().unwrap().len(), 1);
        assert!(!task.is_finished(), "it waits for a login");
        assert!(!st.store.has_starter(Starter::Nifty50).unwrap());
        task.abort();
    }
}
