//! Nuvama's live feed: one TCP socket, one JSON message per line both ways
//! (docs/SPEC.md, Nuvama data and history store, Live ticks).
//!
//! Ported from OpenAlgo (https://github.com/marketcalls/openalgo, AGPL-3.0),
//! broker/nuvama/streaming (nuvama_socket.py, _adapter.py, _mapping.py) at commit
//! 701f303, which follow Nuvama's official Python SDK. What OpenAlgo learned
//! from the live feed:
//!
//! - A subscribe replaces the whole symbol set, so the full set always goes
//!   in one request.
//! - Requests sent back to back can be dropped, so changes are gathered
//!   until they have been quiet for [`QUIET`] (or [`MAX_WAIT`] after the
//!   first), and requests are at least [`SEND_GAP`] apart.
//! - An empty message every 30 s keeps the socket open.
//!
//! Three differences: silence counts as a stall only while a market is open;
//! a quote without a readable time is skipped, since its price may be old;
//! and the backoff starts over only once a quote arrives, so a server that
//! accepts and at once drops connections is not retried every second.
//!
//! The socket is not encrypted and a subscribe carries the session's app id
//! key: that is Nuvama's protocol. Requests are never logged.

use crate::session::NuvamaSession;
use async_trait::async_trait;
use chrono::{DateTime, NaiveDateTime, Utc};
use prism_broker::{BrokerResult, MarketData, SymbolMap};
use prism_core::{InstrumentKey, Tick, ist};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::io;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, watch};
use tokio::time::{Instant, sleep, sleep_until, timeout};

pub const STREAM_ADDR: (&str, u16) = ("ncst.nuvamawealth.com", 9443);

const HEARTBEAT: Duration = Duration::from_secs(30);
/// With symbols subscribed, a market open and nothing at all received for
/// this long, reconnect.
const STALL: Duration = Duration::from_secs(180);
const QUIET: Duration = Duration::from_millis(500);
const MAX_WAIT: Duration = Duration::from_secs(2);
const SEND_GAP: Duration = Duration::from_millis(500);
/// For a connect, and for one write.
const IO_TIMEOUT: Duration = Duration::from_secs(15);
const FIRST_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// A partial line longer than this means the stream is broken: reconnect.
const MAX_PENDING: usize = 1 << 20;
/// Ticks held for a reader that is behind.
const TICKS_HELD: usize = 4096;

/// The feed's state, for the app's "Feed reconnecting".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedStatus {
    /// No current session, or nothing to subscribe to.
    Idle,
    Connected,
    Reconnecting,
}

/// What a subscribe says about the session. No `Debug`: the key is secret.
#[derive(Clone, PartialEq, Eq)]
struct StreamLogin {
    app_id: String,
    account_type: String,
    expires_at: DateTime<Utc>,
}

impl StreamLogin {
    fn of(s: &NuvamaSession) -> Self {
        let account_type = match s.account_type.trim() {
            "" => "EQ",
            t => t,
        };
        Self {
            app_id: s.app_id_key.clone(),
            account_type: account_type.to_owned(),
            expires_at: s.expires_at(),
        }
    }

    /// One line asking for exactly `symbols`; none ends the subscription.
    fn request(&self, symbols: &BTreeSet<String>) -> String {
        let list: Vec<Value> = symbols.iter().map(|s| json!({ "symbol": s })).collect();
        let kind = if symbols.is_empty() {
            "unsubscribe"
        } else {
            "subscribe"
        };
        let body = json!({
            "request": {
                "streaming_type": "quote",
                "data": { "accType": self.account_type, "symbols": list },
                "formFactor": "P",
                "appID": self.app_id,
                "response_format": "json",
                "request_type": kind,
            },
            "echo": {},
        });
        format!("{body}\n")
    }
}

/// One quote message, by Nuvama's streaming symbol (`1594_NSE`, `-29`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Quote {
    pub symbol: String,
    pub ltp: Decimal,
    pub volume: Option<u64>,
    /// When the exchange says it traded; `None` if missing or unreadable.
    pub time: Option<DateTime<Utc>>,
    pub previous_close: Option<Decimal>,
}

/// A number sent as a JSON number or as text, with or without commas.
pub(crate) fn number(v: Option<&Value>) -> Option<Decimal> {
    let text = match v? {
        Value::String(s) => s.replace(',', ""),
        Value::Number(n) => n.to_string(),
        _ => return None,
    };
    let text = text.trim();
    text.parse()
        .ok()
        .or_else(|| Decimal::from_scientific(text).ok())
}

/// `21 Jul 2023, 12:44:55 PM`, the same without a comma (index groups), or
/// `21/07/2023 12:35:39`, in IST.
fn ist_time(text: &str) -> Option<DateTime<Utc>> {
    let forms = [
        "%d %b %Y, %I:%M:%S %p",
        "%d %b %Y %I:%M:%S %p",
        "%d/%m/%Y %H:%M:%S",
    ];
    forms
        .iter()
        .find_map(|f| NaiveDateTime::parse_from_str(text.trim(), f).ok())
        .and_then(|t| t.and_local_timezone(ist()).single())
        .map(|t| t.to_utc())
}

/// Reads one line. `None` for a heartbeat, another kind of message, or a
/// quote without a price.
fn decode(line: &[u8]) -> Option<Quote> {
    let v: Value = serde_json::from_slice(line).ok()?;
    let response = v.get("response")?;
    if response.get("streaming_type")?.as_str()? != "quote" {
        return None;
    }
    quote_of(response.get("data")?)
}

/// The quote in `data`, whose fields the feed and an index group share.
pub(crate) fn quote_of(data: &Value) -> Option<Quote> {
    let symbol = data.get("sym").or_else(|| data.get("symbol"))?.as_str()?;
    let ltp = number(data.get("ltp")).filter(|p| *p > Decimal::ZERO)?;
    let time = ["altt", "ltt"]
        .iter()
        .find_map(|k| ist_time(data.get(*k)?.as_str()?));
    Some(Quote {
        symbol: symbol.to_owned(),
        ltp,
        volume: number(data.get("vol")).and_then(|v| v.trunc().try_into().ok()),
        time,
        previous_close: number(data.get("c")).filter(|p| *p > Decimal::ZERO),
    })
}

/// Splits whole lines off the front of `pending`.
fn take_lines(pending: &mut Vec<u8>, mut each: impl FnMut(&[u8])) {
    let Some(end) = pending.iter().rposition(|b| *b == b'\n') else {
        return;
    };
    for line in pending[..end].split(|b| *b == b'\n') {
        let line = line.trim_ascii();
        if !line.is_empty() && line != b"{}" {
            each(line);
        }
    }
    pending.drain(..=end);
}

/// Why a connection ended.
enum Ended {
    /// The session ran out, or another one (or none) is to be used.
    SessionOver,
    /// The plugin is gone.
    Closed,
}

type OpenMarket = dyn Fn() -> bool + Send + Sync;

/// Given each quote line, for test data (`--record-dir`).
pub type QuoteRecorder = Box<dyn FnMut(&str) + Send>;

/// The fields of a quote that a recording keeps: all that real quotes had on
/// 24 Dec 2026, and all market data.
const RECORDED_FIELDS: [&str; 35] = [
    "aPr",
    "aSz",
    "altt",
    "avgPrc",
    "bPr",
    "bSz",
    "c",
    "chg",
    "chgp",
    "futPrc",
    "h",
    "hCL",
    "indCP",
    "l",
    "lCL",
    "ltp",
    "ltq",
    "ltt",
    "lut",
    "mO",
    "ntTrdVal",
    "o",
    "oI",
    "oiChg",
    "oiChgp",
    "refLP",
    "spotPrc",
    "sym",
    "symbol",
    "tBQ",
    "tSQ",
    "ttlImbalance",
    "vol",
    "yHgh",
    "yLw",
];

/// The [`RECORDED_FIELDS`] of the quote in `line`, or `None` for any other
/// message. Everything else (Nuvama echoes parts of a request) is left out:
/// a recording must not hold the app id key or account data.
fn recordable(line: &[u8]) -> Option<String> {
    let v: Value = serde_json::from_slice(line).ok()?;
    let r = v.get("response")?;
    let (kind, data) = (r.get("streaming_type")?, r.get("data")?.as_object()?);
    let data: serde_json::Map<String, Value> = data
        .iter()
        .filter(|(k, _)| RECORDED_FIELDS.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    (kind == "quote")
        .then(|| json!({ "response": { "streaming_type": kind, "data": data } }).to_string())
}

/// The names at the top of a message and in its response, to say in the log
/// what an unexpected one looks like without its values.
fn shape(line: &[u8]) -> String {
    let names = |v: Option<&Value>| -> Vec<String> {
        v.and_then(Value::as_object)
            .map(|o| o.keys().cloned().collect())
            .unwrap_or_default()
    };
    match serde_json::from_slice::<Value>(line) {
        Ok(v) => format!(
            "{:?}, response {:?}",
            names(Some(&v)),
            names(v.get("response"))
        ),
        Err(_) => format!("not JSON, {} bytes", line.len()),
    }
}

/// Keeps the socket up and the symbol set sent.
struct Client {
    login: watch::Receiver<Option<StreamLogin>>,
    symbols: watch::Receiver<BTreeSet<String>>,
    status: watch::Sender<FeedStatus>,
    market_open: Arc<OpenMarket>,
}

impl Client {
    /// Connects with `connect` whenever there is a session and something to
    /// subscribe to. Ends when the plugin is dropped. `on_line` says whether
    /// a line was a quote: only those start the backoff over, so a server
    /// that answers with an error and hangs up is not retried every second.
    async fn run<S, F>(
        mut self,
        mut connect: impl FnMut() -> F,
        mut on_line: impl FnMut(&[u8]) -> bool,
    ) where
        S: AsyncRead + AsyncWrite + Unpin,
        F: Future<Output = io::Result<S>>,
    {
        let mut backoff = FIRST_BACKOFF;
        loop {
            let Some(login) = self.ready().await else {
                return;
            };
            let mut heard = false;
            let ended = match timeout(IO_TIMEOUT, connect()).await {
                Ok(Ok(socket)) => {
                    self.connection(socket, &login, &mut |line| {
                        heard |= on_line(line);
                    })
                    .await
                }
                Ok(Err(e)) => Err(e),
                Err(_) => Err(io::Error::other("no answer to the connection")),
            };
            if heard {
                backoff = FIRST_BACKOFF;
            }
            match ended {
                Ok(Ended::Closed) => return,
                Ok(Ended::SessionOver) => backoff = FIRST_BACKOFF,
                Err(e) => {
                    tracing::warn!(error = %e, retry_in = ?backoff, "Nuvama feed lost; reconnecting");
                    self.status.send_replace(FeedStatus::Reconnecting);
                    tokio::select! {
                        () = sleep(backoff) => backoff = (backoff * 2).min(MAX_BACKOFF),
                        changed = self.login.changed() => {
                            if changed.is_err() {
                                return;
                            }
                            backoff = FIRST_BACKOFF;
                        }
                    }
                }
            }
        }
    }

    /// Waits for a current session and a non-empty set. `None` once the
    /// plugin is gone.
    async fn ready(&mut self) -> Option<StreamLogin> {
        loop {
            let login = self.login.borrow_and_update().clone();
            let wanted = !self.symbols.borrow_and_update().is_empty();
            if let Some(l) = login.filter(|l| wanted && Utc::now() < l.expires_at) {
                return Some(l);
            }
            self.status.send_replace(FeedStatus::Idle);
            tokio::select! {
                r = self.login.changed() => r.ok()?,
                r = self.symbols.changed() => r.ok()?,
            }
        }
    }

    async fn connection<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        mut socket: S,
        login: &StreamLogin,
        on_line: &mut impl FnMut(&[u8]),
    ) -> io::Result<Ended> {
        // The login may have changed or ended while connecting: a retired
        // key must not be sent.
        if self.login.has_changed().unwrap_or(true) {
            return Ok(Ended::SessionOver);
        }
        // A new socket has nothing subscribed: send the whole set at once.
        let mut sent = self.symbols.borrow_and_update().clone();
        write(&mut socket, &login.request(&sent)).await?;
        self.status.send_replace(FeedStatus::Connected);
        tracing::info!(symbols = sent.len(), "Nuvama feed connected");

        let now = Instant::now();
        let (mut last_sent, mut last_heard, mut next_beat) = (now, now, now + HEARTBEAT);
        // The first and the latest change not sent yet.
        let mut changed: Option<(Instant, Instant)> = None;
        let mut pending = Vec::new();
        loop {
            let send_at = changed.map(|(first, last)| {
                (last + QUIET)
                    .min(first + MAX_WAIT)
                    .max(last_sent + SEND_GAP)
            });
            tokio::select! {
                read = socket.read_buf(&mut pending) => {
                    if read? == 0 {
                        return Err(io::Error::other("closed by Nuvama"));
                    }
                    last_heard = Instant::now();
                    take_lines(&mut pending, &mut *on_line);
                    if pending.len() > MAX_PENDING {
                        return Err(io::Error::other("a line that never ends"));
                    }
                }
                r = self.symbols.changed() => {
                    if r.is_err() {
                        return Ok(Ended::Closed);
                    }
                    self.symbols.borrow_and_update();
                    let now = Instant::now();
                    changed = Some((changed.map_or(now, |(first, _)| first), now));
                }
                r = self.login.changed() => {
                    return Ok(if r.is_err() { Ended::Closed } else { Ended::SessionOver });
                }
                () = sleep_until(send_at.unwrap_or(now)), if send_at.is_some() => {
                    changed = None;
                    let wanted = self.symbols.borrow_and_update().clone();
                    if wanted != sent {
                        write(&mut socket, &login.request(&wanted)).await?;
                        tracing::info!(symbols = wanted.len(), "Nuvama feed: symbol set sent");
                        last_sent = Instant::now();
                        // Silence with nothing subscribed is not a stall. Any
                        // other change must not put one off (OpenAlgo's does).
                        if sent.is_empty() {
                            last_heard = last_sent;
                        }
                        sent = wanted;
                    }
                }
                () = sleep_until(next_beat) => {
                    // Checked here, not with one long sleep: that would stop
                    // counting while the computer is suspended.
                    if Utc::now() >= login.expires_at {
                        tracing::info!("Nuvama feed: the session has run out, log in again");
                        return Ok(Ended::SessionOver);
                    }
                    // Before the write, so a slow one cannot delay the next check.
                    next_beat = Instant::now() + HEARTBEAT;
                    write(&mut socket, "{}\n").await?;
                    // The 180 s count from the open, not from before it.
                    if !(self.market_open)() {
                        last_heard = Instant::now();
                    }
                }
                () = sleep_until(last_heard + STALL) => {
                    if !sent.is_empty() && (self.market_open)() {
                        return Err(io::Error::other("nothing received for 180 s"));
                    }
                    last_heard = Instant::now();
                }
            }
        }
    }
}

async fn write(socket: &mut (impl AsyncWrite + Unpin), line: &str) -> io::Result<()> {
    timeout(IO_TIMEOUT, socket.write_all(line.as_bytes()))
        .await
        .map_err(|_| io::Error::other("a write did not finish"))?
}

/// Nuvama's [`MarketData`]: the wanted symbols in, ticks out.
pub struct NuvamaFeed {
    tokens: Arc<dyn SymbolMap>,
    /// The instrument for each subscribed streaming symbol.
    keys: Arc<RwLock<HashMap<String, InstrumentKey>>>,
    /// Instruments already warned about, so each is named once.
    warned: Mutex<HashSet<InstrumentKey>>,
    symbols: watch::Sender<BTreeSet<String>>,
    login: watch::Sender<Option<StreamLogin>>,
    status: watch::Receiver<FeedStatus>,
    ticks: broadcast::Sender<Tick>,
}

impl NuvamaFeed {
    /// Starts the feed's task; it connects once there is a session and a
    /// symbol (see `NuvamaPlugin::with_feed`).
    pub(crate) fn start(
        tokens: Arc<dyn SymbolMap>,
        in_session: impl Fn(&InstrumentKey, DateTime<Utc>) -> bool + Send + Sync + 'static,
        record: Option<QuoteRecorder>,
    ) -> Self {
        let (feed, client) = Self::build(tokens, in_session);
        let on_line = feed.line_reader(record);
        tokio::spawn(client.run(|| TcpStream::connect(STREAM_ADDR), on_line));
        feed
    }

    fn build(
        tokens: Arc<dyn SymbolMap>,
        in_session: impl Fn(&InstrumentKey, DateTime<Utc>) -> bool + Send + Sync + 'static,
    ) -> (Self, Client) {
        let keys: Arc<RwLock<HashMap<String, InstrumentKey>>> = Arc::default();
        let wanted = keys.clone();
        // Silence is a fault if any wanted instrument should be trading.
        let market_open = Arc::new(move || {
            let now = Utc::now();
            let keys = wanted.read().unwrap_or_else(PoisonError::into_inner);
            keys.values().any(|k| in_session(k, now))
        });
        let (symbols, symbols_rx) = watch::channel(BTreeSet::new());
        let (login, login_rx) = watch::channel(None);
        let (status_tx, status) = watch::channel(FeedStatus::Idle);
        let feed = Self {
            tokens,
            keys,
            warned: Mutex::default(),
            symbols,
            login,
            status,
            ticks: broadcast::channel(TICKS_HELD).0,
        };
        let client = Client {
            login: login_rx,
            symbols: symbols_rx,
            status: status_tx,
            market_open,
        };
        (feed, client)
    }

    /// Turns lines into ticks for the instruments wanted now.
    fn line_reader(
        &self,
        mut record: Option<QuoteRecorder>,
    ) -> impl FnMut(&[u8]) -> bool + Send + 'static {
        let (keys, ticks) = (self.keys.clone(), self.ticks.clone());
        // Each kind of surprise is logged once.
        let (mut unread, mut untimed) = (false, false);
        move |line| {
            if let Some(record) = &mut record
                && let Some(quote) = recordable(line)
            {
                record(&quote);
            }
            let Some(q) = decode(line) else {
                if !std::mem::replace(&mut unread, true) {
                    tracing::warn!(names = %shape(line), "a Nuvama feed message is not a quote with a price; skipping these");
                }
                return false;
            };
            let keys = keys.read().unwrap_or_else(PoisonError::into_inner);
            // A late quote for a symbol no longer wanted.
            let Some(instrument) = keys.get(&q.symbol).cloned() else {
                return true;
            };
            // Its price may be hours old, so it must not value an order or
            // build a candle.
            let Some(time) = q.time else {
                if !std::mem::replace(&mut untimed, true) {
                    tracing::warn!(%instrument, "a Nuvama quote has no readable time; skipping these");
                }
                return true;
            };
            // No reader is not an error.
            let _ = ticks.send(Tick {
                instrument,
                ltp: q.ltp,
                volume: q.volume,
                time,
                previous_close: q.previous_close,
            });
            true
        }
    }

    /// Connects again with a new session.
    pub(crate) fn use_session(&self, session: &NuvamaSession) {
        self.login.send_replace(Some(StreamLogin::of(session)));
    }

    /// Disconnects until the next login: Nuvama refused the session.
    pub(crate) fn end_session(&self) {
        self.login.send_replace(None);
    }

    #[cfg(test)]
    pub(crate) fn has_session(&self) -> bool {
        self.login.borrow().is_some()
    }

    pub fn status(&self) -> watch::Receiver<FeedStatus> {
        self.status.clone()
    }
}

#[async_trait]
impl MarketData for NuvamaFeed {
    fn id(&self) -> &'static str {
        crate::NUVAMA_ID
    }

    /// Replaces the whole set. An instrument Nuvama does not list is left
    /// out with a warning, so it cannot stop the others. So are two that
    /// share a streaming symbol: a quote would not say which it is for.
    async fn subscribe(&self, instruments: &[InstrumentKey]) -> BrokerResult<()> {
        let mut keys: HashMap<String, InstrumentKey> = HashMap::new();
        let mut shared = HashSet::new();
        for i in instruments {
            match self.tokens.broker_symbol(i) {
                Some(symbol) => {
                    if let Some(other) = keys.insert(symbol.clone(), i.clone())
                        && other != *i
                    {
                        let mut warned = self.warned.lock().unwrap_or_else(PoisonError::into_inner);
                        if warned.insert(i.clone()) | warned.insert(other.clone()) {
                            tracing::warn!(one = %other, two = %i, "Nuvama gives these the same streaming symbol; no live data for either");
                        }
                        shared.insert(symbol);
                    }
                }
                None => {
                    let mut warned = self.warned.lock().unwrap_or_else(PoisonError::into_inner);
                    if warned.insert(i.clone()) {
                        tracing::warn!(instrument = %i, "Nuvama has no live data for this");
                    }
                }
            }
        }
        keys.retain(|symbol, _| !shared.contains(symbol));
        let wanted: BTreeSet<String> = keys.keys().cloned().collect();
        *self.keys.write().unwrap_or_else(PoisonError::into_inner) = keys;
        self.symbols.send_if_modified(|set| {
            let new = *set != wanted;
            *set = wanted;
            new
        });
        Ok(())
    }

    fn ticks(&self) -> broadcast::Receiver<Tick> {
        self.ticks.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::tests::session;
    use prism_core::Exchange;
    use rust_decimal_macros::dec;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use tokio::io::{AsyncBufReadExt, BufReader, DuplexStream, duplex};
    use tokio::sync::mpsc;

    /// Real lines, with a break in the feed (testdata/nuvama/README.md).
    const RECORDED: &str = include_str!("../../../testdata/nuvama/ticks.jsonl");

    /// A recorded INFY quote.
    fn infy() -> &'static str {
        RECORDED.lines().next().unwrap()
    }

    fn set(symbols: &[&str]) -> BTreeSet<String> {
        symbols.iter().map(|s| s.to_string()).collect()
    }

    fn login() -> NuvamaSession {
        let mut s = session("2026-12-21T03:45:00Z");
        s.logged_in_at = Utc::now();
        s
    }

    #[test]
    fn a_quote_line_decodes() {
        let q = decode(infy().as_bytes()).unwrap();
        assert_eq!(q.previous_close, Some(dec!(1106.00)));
        assert_eq!(q.symbol, "1594_NSE");
        assert_eq!((q.ltp, q.volume), (dec!(1094.50), Some(1_832_334)));
        // 11:12:00 IST, when it traded; `ltt` says 11:12:01.
        assert_eq!(q.time.unwrap().to_rfc3339(), "2026-12-24T05:42:00+00:00");
    }

    /// Shaped by hand: forms OpenAlgo reads that the recording does not have.
    #[test]
    fn other_forms_of_a_quote_decode() {
        let commas = r#"{"response":{"streaming_type":"quote","data":{"sym":"1594_NSE","ltp":"1,512.35","vol":"12,34,567"}}}"#;
        let q = decode(commas.as_bytes()).unwrap();
        assert_eq!(
            (q.ltp, q.volume, q.time),
            (dec!(1512.35), Some(1_234_567), None)
        );
        // Numbers, the other name and the other time format.
        let index = r#"{"response":{"streaming_type":"quote","data":{"symbol":"-29","ltp":24000.05,"ltt":"21/12/2026 15:29:59"}}}"#;
        let q = decode(index.as_bytes()).unwrap();
        assert_eq!(
            (q.symbol.as_str(), q.ltp, q.volume),
            ("-29", dec!(24000.05), None)
        );
        assert_eq!(q.time.unwrap().to_rfc3339(), "2026-12-21T09:59:59+00:00");
    }

    #[test]
    fn every_recorded_line_decodes() {
        let mut last: HashMap<String, Quote> = HashMap::new();
        let mut breaks = Vec::new();
        for line in RECORDED.lines() {
            // The recorder kept nothing beyond the quote.
            assert_eq!(recordable(line.as_bytes()).as_deref(), Some(line));
            let q = decode(line.as_bytes()).unwrap();
            let at = q.time.unwrap();
            if let Some(before) = last.insert(q.symbol.clone(), q.clone()) {
                // Time and the day's volume only go up.
                assert!(at >= before.time.unwrap() && q.volume >= before.volume);
                if (at - before.time.unwrap()).num_seconds() > 60 {
                    breaks.push(q.symbol);
                }
            }
        }
        // Wi-Fi was off for three minutes; both symbols came back.
        breaks.sort();
        assert_eq!(breaks, ["-29", "1594_NSE"]);
        assert_eq!(last["1594_NSE"].volume, Some(1_869_445));
        // An index has no volume of its own.
        assert_eq!(last["-29"].volume, Some(0));
    }

    #[test]
    fn lines_without_a_price_are_skipped() {
        for line in [
            "{}",
            "not json",
            r#"{"response":{"streaming_type":"quote2","data":{"sym":"1594_NSE","ltp":"1"}}}"#,
            r#"{"response":{"streaming_type":"quote","data":{"sym":"1594_NSE","ltp":"--"}}}"#,
            r#"{"response":{"streaming_type":"quote","data":{"sym":"1594_NSE","ltp":0}}}"#,
            r#"{"response":{"streaming_type":"quote","data":{"ltp":"1500"}}}"#,
        ] {
            assert_eq!(decode(line.as_bytes()), None, "{line}");
        }
    }

    #[test]
    fn a_recording_keeps_the_quote_and_nothing_else() {
        let line = r#"{"response":{"streaming_type":"quote","appID":"KEY-1","data":{"sym":"-29","ltp":"24000.05","appID":"KEY-1","accId":"KEY-1"}},"echo":{"appID":"KEY-1"}}"#;
        let kept = recordable(line.as_bytes()).unwrap();
        assert!(!kept.contains("KEY-1"), "{kept}");
        assert_eq!(decode(kept.as_bytes()), decode(line.as_bytes()));
        assert!(decode(kept.as_bytes()).is_some());
        assert_eq!(recordable(br#"{"error":{"appID":"KEY-1"}}"#), None);
        // Nor does the log line for an unexpected message.
        let shown = shape(br#"{"error":{"appID":"KEY-1"}}"#);
        assert!(shown.contains("error") && !shown.contains("KEY-1"));
    }

    #[test]
    fn lines_split_across_reads_are_joined() {
        let mut seen = Vec::new();
        let mut pending = b"{\"a\":1}\r\n{}\n{\"b\"".to_vec();
        take_lines(&mut pending, |l| seen.push(l.to_vec()));
        assert_eq!(pending, b"{\"b\"");
        pending.extend(b":2}\n");
        take_lines(&mut pending, |l| seen.push(l.to_vec()));
        assert_eq!(seen, [b"{\"a\":1}".to_vec(), b"{\"b\":2}".to_vec()]);
        assert!(pending.is_empty());
    }

    /// The feed against pretend servers, on a paused clock.
    struct Rig {
        feed: NuvamaFeed,
        servers: mpsc::UnboundedReceiver<(Instant, Server)>,
        refuse: Arc<Mutex<VecDeque<()>>>,
        attempts: Arc<Mutex<Vec<Instant>>>,
        market_open: Arc<AtomicBool>,
        /// How long the next connections take.
        connect_ms: Arc<AtomicU64>,
    }

    type Server = BufReader<DuplexStream>;

    struct Tokens;
    impl SymbolMap for Tokens {
        fn broker_symbol(&self, key: &InstrumentKey) -> Option<String> {
            match key.symbol.as_str() {
                "NIFTY" => Some("-29".into()),
                "INFY" => Some("1594_NSE".into()),
                "TCS" => Some("11536_NSE".into()),
                "TWIN1" | "TWIN2" => Some("7_NSE".into()),
                _ => None,
            }
        }
    }

    fn key(symbol: &str) -> InstrumentKey {
        let exchange = if symbol == "NIFTY" {
            Exchange::NseIndex
        } else {
            Exchange::Nse
        };
        InstrumentKey::new(exchange, symbol)
    }

    fn rig(market_open: bool, refusals: usize) -> Rig {
        let market_open = Arc::new(AtomicBool::new(market_open));
        let open = market_open.clone();
        let in_session = move |_: &InstrumentKey, _| open.load(Ordering::Relaxed);
        let (feed, client) = NuvamaFeed::build(Arc::new(Tokens), in_session);
        let (tx, servers) = mpsc::unbounded_channel();
        let refuse = Arc::new(Mutex::new(VecDeque::from(vec![(); refusals])));
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let (r, a) = (refuse.clone(), attempts.clone());
        let connect_ms = Arc::new(AtomicU64::new(0));
        let delay = connect_ms.clone();
        let connect = move || {
            a.lock().unwrap().push(Instant::now());
            let refused = r.lock().unwrap().pop_front().is_some();
            let tx = tx.clone();
            let delay = Duration::from_millis(delay.load(Ordering::Relaxed));
            async move {
                sleep(delay).await;
                if refused {
                    return Err(io::Error::other("refused"));
                }
                let (ours, theirs) = duplex(1 << 16);
                let _ = tx.send((Instant::now(), BufReader::new(theirs)));
                Ok(ours)
            }
        };
        tokio::spawn(client.run(connect, feed.line_reader(None)));
        Rig {
            feed,
            servers,
            refuse,
            attempts,
            market_open,
            connect_ms,
        }
    }

    impl Rig {
        async fn want(&self, symbols: &[&str]) {
            let keys: Vec<_> = symbols.iter().map(|s| key(s)).collect();
            self.feed.subscribe(&keys).await.unwrap();
        }

        async fn server(&mut self) -> Server {
            self.servers.recv().await.unwrap().1
        }
    }

    /// The next request that is not a heartbeat: its type and symbols.
    async fn request(server: &mut Server) -> (String, BTreeSet<String>) {
        loop {
            let mut line = String::new();
            assert!(server.read_line(&mut line).await.unwrap() > 0, "closed");
            let v: Value = serde_json::from_str(&line).unwrap();
            let Some(r) = v.get("request") else { continue };
            assert_eq!(r["streaming_type"], "quote");
            assert_eq!(r["appID"], login().app_id_key);
            let symbols = r["data"]["symbols"].as_array().unwrap();
            return (
                r["request_type"].as_str().unwrap().to_owned(),
                symbols
                    .iter()
                    .map(|s| s["symbol"].as_str().unwrap().to_owned())
                    .collect(),
            );
        }
    }

    fn subscribe(symbols: &[&str]) -> (String, BTreeSet<String>) {
        ("subscribe".into(), set(symbols))
    }

    #[tokio::test(start_paused = true)]
    async fn it_connects_only_with_a_session_and_a_symbol() {
        let mut rig = rig(true, 0);
        rig.want(&["NIFTY"]).await;
        sleep(Duration::from_secs(60)).await;
        assert!(rig.servers.try_recv().is_err());
        assert_eq!(*rig.feed.status().borrow(), FeedStatus::Idle);
        // Yesterday's session is no use either.
        rig.feed.use_session(&session("2026-01-05T04:00:00Z"));
        sleep(Duration::from_secs(60)).await;
        assert!(rig.servers.try_recv().is_err());
        rig.feed.use_session(&login());
        assert_eq!(request(&mut rig.server().await).await, subscribe(&["-29"]));
        assert_eq!(*rig.feed.status().borrow(), FeedStatus::Connected);
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_of_changes_sends_one_request_with_the_whole_set() {
        let mut rig = rig(true, 0);
        rig.feed.use_session(&login());
        rig.want(&["NIFTY"]).await;
        let mut server = rig.server().await;
        request(&mut server).await;
        sleep(Duration::from_secs(5)).await;
        let start = Instant::now();
        rig.want(&["NIFTY", "INFY"]).await;
        sleep(Duration::from_millis(100)).await;
        // One with no Nuvama symbol does not stop the rest.
        rig.want(&["NIFTY", "INFY", "TCS", "NOSUCH"]).await;
        assert_eq!(
            request(&mut server).await,
            subscribe(&["-29", "1594_NSE", "11536_NSE"])
        );
        assert_eq!(start.elapsed().as_millis() / 100, 6);
        // Emptying the set ends the subscription, on the same socket.
        rig.want(&[]).await;
        assert_eq!(
            request(&mut server).await,
            ("unsubscribe".into(), BTreeSet::new())
        );
        assert_eq!(rig.attempts.lock().unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_that_never_settles_still_goes_out() {
        let mut rig = rig(true, 0);
        rig.feed.use_session(&login());
        rig.want(&["NIFTY"]).await;
        let mut server = rig.server().await;
        request(&mut server).await;
        sleep(Duration::from_secs(5)).await;
        let start = Instant::now();
        let feed = &rig.feed;
        let flip = async {
            loop {
                feed.subscribe(&[key("INFY")]).await.unwrap();
                sleep(Duration::from_millis(200)).await;
                feed.subscribe(&[key("TCS")]).await.unwrap();
                sleep(Duration::from_millis(200)).await;
            }
        };
        tokio::select! {
            () = flip => unreachable!(),
            _ = request(&mut server) => {}
        }
        assert!(start.elapsed() >= MAX_WAIT && start.elapsed() < MAX_WAIT * 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_heartbeat_goes_out_every_30_seconds() {
        let mut rig = rig(false, 0);
        rig.feed.use_session(&login());
        rig.want(&["NIFTY"]).await;
        let mut server = rig.server().await;
        request(&mut server).await;
        let start = Instant::now();
        for n in 1..=3 {
            let mut line = String::new();
            server.read_line(&mut line).await.unwrap();
            assert_eq!(line, "{}\n");
            assert_eq!(start.elapsed().as_secs(), 30 * n);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn silence_in_a_session_reconnects_and_resubscribes() {
        let mut rig = rig(true, 0);
        rig.feed.use_session(&login());
        rig.want(&["NIFTY", "INFY"]).await;
        let (first, mut server) = rig.servers.recv().await.unwrap();
        request(&mut server).await;
        // Anything received, even for nobody, puts the stall off.
        sleep(Duration::from_secs(100)).await;
        server.get_mut().write_all(b"{}\n").await.unwrap();
        let (second, mut again) = rig.servers.recv().await.unwrap();
        // 100 s, 180 s of silence, then the first backoff.
        assert_eq!((second - first).as_secs(), 281);
        assert_eq!(request(&mut again).await, subscribe(&["-29", "1594_NSE"]));
    }

    #[tokio::test(start_paused = true)]
    async fn changing_symbols_does_not_put_a_stall_off() {
        let mut rig = rig(true, 0);
        rig.feed.use_session(&login());
        rig.want(&["NIFTY"]).await;
        let (first, _server) = rig.servers.recv().await.unwrap();
        for symbols in [["NIFTY", "INFY"], ["NIFTY", "TCS"]] {
            sleep(Duration::from_secs(80)).await;
            rig.want(&symbols).await;
        }
        let (second, mut again) = rig.servers.recv().await.unwrap();
        assert_eq!((second - first).as_secs(), 181);
        assert_eq!(request(&mut again).await, subscribe(&["-29", "11536_NSE"]));
    }

    #[tokio::test(start_paused = true)]
    async fn silence_with_nothing_subscribed_is_not_a_stall() {
        let mut rig = rig(true, 0);
        rig.feed.use_session(&login());
        rig.want(&["NIFTY"]).await;
        let (_, _server) = rig.servers.recv().await.unwrap();
        sleep(Duration::from_secs(5)).await;
        rig.want(&[]).await;
        sleep(Duration::from_secs(170)).await;
        rig.want(&["INFY"]).await;
        sleep(Duration::from_secs(170)).await;
        assert_eq!(rig.attempts.lock().unwrap().len(), 1);
        sleep(Duration::from_secs(20)).await;
        assert_eq!(rig.attempts.lock().unwrap().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_that_ends_closes_the_feed_until_the_next_login() {
        let mut rig = rig(true, 0);
        let mut status = rig.feed.status();
        // Runs out while connected. The expiry is real time, not the paused
        // clock's.
        let mut short = StreamLogin::of(&login());
        short.expires_at = Utc::now() + chrono::Duration::seconds(1);
        rig.feed.login.send_replace(Some(short));
        rig.want(&["NIFTY"]).await;
        let mut server = rig.server().await;
        request(&mut server).await;
        std::thread::sleep(Duration::from_millis(1100));
        status.wait_for(|s| *s == FeedStatus::Idle).await.unwrap();

        // Refused with a 401.
        rig.feed.use_session(&login());
        request(&mut rig.server().await).await;
        rig.feed.end_session();
        status.wait_for(|s| *s == FeedStatus::Idle).await.unwrap();
        sleep(Duration::from_secs(3600)).await;
        assert_eq!(rig.attempts.lock().unwrap().len(), 2);

        // The whole set goes out again.
        rig.feed.use_session(&login());
        assert_eq!(request(&mut rig.server().await).await, subscribe(&["-29"]));
    }

    #[tokio::test(start_paused = true)]
    async fn silence_while_the_market_is_closed_is_not_a_stall() {
        let mut rig = rig(false, 0);
        rig.feed.use_session(&login());
        rig.want(&["NIFTY"]).await;
        let mut server = rig.server().await;
        request(&mut server).await;
        sleep(Duration::from_secs(3600)).await;
        assert_eq!(rig.attempts.lock().unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn silence_counts_from_the_open() {
        let mut rig = rig(false, 0);
        rig.feed.use_session(&login());
        rig.want(&["NIFTY"]).await;
        let (_, _server) = rig.servers.recv().await.unwrap();
        // 170 s into a check when the market opens.
        sleep(Duration::from_secs(3600 + 170)).await;
        rig.market_open.store(true, Ordering::Relaxed);
        let open = Instant::now();
        let (again, _server) = rig.servers.recv().await.unwrap();
        // Within one 30 s heartbeat of 180 s, then the first backoff.
        let waited = (again - open).as_secs();
        assert!((150..=181).contains(&waited), "{waited}");
    }

    #[tokio::test(start_paused = true)]
    async fn instruments_sharing_a_streaming_symbol_get_no_ticks() {
        let mut rig = rig(true, 0);
        rig.feed.use_session(&login());
        rig.want(&["TWIN1", "INFY", "TWIN2"]).await;
        let mut server = rig.server().await;
        assert_eq!(request(&mut server).await, subscribe(&["1594_NSE"]));
        // The same instrument twice is no conflict, nor is one of the two.
        rig.want(&["TWIN1", "TWIN1"]).await;
        assert_eq!(request(&mut server).await, subscribe(&["7_NSE"]));
    }

    #[tokio::test(start_paused = true)]
    async fn the_backoff_doubles_to_30_seconds_until_data_arrives() {
        let mut rig = rig(true, 7);
        rig.feed.use_session(&login());
        rig.want(&["INFY"]).await;
        let mut status = rig.feed.status();
        let mut server = rig.server().await;
        let gaps = |rig: &Rig| -> Vec<u64> {
            let at = rig.attempts.lock().unwrap();
            at.windows(2).map(|w| (w[1] - w[0]).as_secs()).collect()
        };
        assert_eq!(gaps(&rig), [1, 2, 4, 8, 16, 30, 30]);
        // Accepted but dropped without data: still 30 s.
        request(&mut server).await;
        drop(server);
        let mut server = rig.server().await;
        assert_eq!(gaps(&rig).last(), Some(&30));
        // An error is not data: still 30 s.
        request(&mut server).await;
        let refusal = b"{\"error\":{\"errMsg\":\"Invalid session\"}}\n";
        server.get_mut().write_all(refusal).await.unwrap();
        sleep(Duration::from_secs(1)).await;
        drop(server);
        let mut server = rig.server().await;
        assert_eq!(gaps(&rig).last(), Some(&31));
        // A quote arrived: the next loss starts over at 1 s.
        request(&mut server).await;
        server
            .get_mut()
            .write_all(format!("{}\n", infy()).as_bytes())
            .await
            .unwrap();
        sleep(Duration::from_secs(1)).await;
        drop(server);
        status
            .wait_for(|s| *s == FeedStatus::Reconnecting)
            .await
            .unwrap();
        rig.server().await;
        assert_eq!(gaps(&rig).last(), Some(&2));
        assert!(rig.refuse.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_login_reconnects_at_once() {
        let mut rig = rig(true, 0);
        rig.feed.use_session(&login());
        rig.want(&["NIFTY"]).await;
        let _old = rig.server().await;
        sleep(Duration::from_secs(5)).await;
        let start = Instant::now();
        rig.feed.use_session(&login());
        assert_eq!(request(&mut rig.server().await).await, subscribe(&["-29"]));
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_login_that_ends_while_connecting_is_never_sent() {
        let mut rig = rig(true, 0);
        rig.connect_ms.store(1000, Ordering::Relaxed);
        rig.feed.use_session(&login());
        rig.want(&["NIFTY"]).await;
        sleep(Duration::from_millis(500)).await;
        rig.feed.end_session();
        let mut line = String::new();
        let read = rig.server().await.read_line(&mut line).await;
        assert_eq!((read.unwrap(), line.as_str()), (0, ""));
        assert_eq!(*rig.feed.status().borrow(), FeedStatus::Idle);
    }

    #[tokio::test(start_paused = true)]
    async fn quotes_become_ticks_for_wanted_instruments_only() {
        let mut rig = rig(true, 0);
        rig.feed.use_session(&login());
        rig.want(&["INFY"]).await;
        let mut ticks = rig.feed.ticks();
        let mut server = rig.server().await;
        request(&mut server).await;
        let other = infy().replace("1594_NSE", "11536_NSE");
        let untimed = infy().replace("24 Dec 2026", "--");
        assert_eq!(decode(untimed.as_bytes()).unwrap().time, None);
        server
            .get_mut()
            .write_all(format!("{other}\n{untimed}\n{}\n", infy()).as_bytes())
            .await
            .unwrap();
        let tick = ticks.recv().await.unwrap();
        assert_eq!((tick.instrument, tick.ltp), (key("INFY"), dec!(1094.50)));
        assert_eq!(tick.time.to_rfc3339(), "2026-12-24T05:42:00+00:00");
        assert!(ticks.try_recv().is_err());
    }

    #[test]
    fn an_empty_account_type_means_equity() {
        let mut s = login();
        s.account_type = " ".into();
        assert_eq!(StreamLogin::of(&s).account_type, "EQ");
    }
}
