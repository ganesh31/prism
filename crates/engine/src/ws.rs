//! `GET /ws`: one connection of the app (docs/SPEC.md, Engine API,
//! WebSocket). The subscribe message has OpenAlgo's shape; no code is ported.

use crate::live::{self, Hold};
use crate::orders::invalid;
use crate::{AppState, Shared, authorized, unauthorized};
use axum::extract::State;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade, close_code};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use prism_core::InstrumentKey;
use serde::Deserialize;
use serde_json::{Value, json};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast::Receiver;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};
use tokio::time::{MissedTickBehavior, interval, timeout};

/// Most symbols on one connection.
const MAX_SYMBOLS: usize = 500;
/// Largest message a client may send: 500 symbols fit easily.
const MAX_INCOMING: usize = 64 * 1024;
/// A client that takes longer than this to accept a message is gone.
const SEND_LIMIT: Duration = Duration::from_secs(10);
/// How often a quiet connection is tried.
const PING: Duration = Duration::from_secs(30);

/// The two directions of a connection; tests use channels.
pub trait Socket: Send {
    /// The next message, or `None` once the connection is over.
    fn next(&mut self) -> impl Future<Output = Option<Message>> + Send;
    /// Whether the connection took it.
    fn send(&mut self, message: Message) -> impl Future<Output = bool> + Send;
}

impl Socket for WebSocket {
    async fn next(&mut self) -> Option<Message> {
        self.recv().await?.ok()
    }
    async fn send(&mut self, message: Message) -> bool {
        WebSocket::send(self, message).await.is_ok()
    }
}

pub async fn upgrade(
    State(st): State<Shared>,
    headers: HeaderMap,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    if !authorized(&st, &headers, None) {
        return unauthorized().into_response();
    }
    match ws {
        Ok(ws) => ws
            .max_message_size(MAX_INCOMING)
            .on_upgrade(move |socket| async move { serve(socket, &st).await }),
        Err(e) => invalid(e.body_text()).into_response(),
    }
}

/// Serves one connection until it ends or falls too far behind.
pub async fn serve(mut socket: impl Socket, st: &AppState) {
    let mut feeds = st.live.subscribe();
    let mut hold = st.live.hold();
    // Read after subscribing, so no change is missed.
    let mut out: Vec<_> = st
        .live
        .last_status()
        .map(Message::Text)
        .into_iter()
        .collect();
    let mut ping = interval(PING);
    ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // A tick read too early, while looking for those before a message.
    let mut next_tick: Option<Arc<live::Message>> = None;
    loop {
        for message in out {
            match timeout(SEND_LIMIT, socket.send(message)).await {
                Ok(true) => {}
                Ok(false) => return,
                Err(_) => {
                    tracing::warn!("an app connection stopped reading; closing it");
                    return;
                }
            }
        }
        out = tokio::select! {
            // Ticks last: a flood of them must not hold up the rest.
            biased;
            Ok(()) = feeds.lost.changed() => {
                return close(&mut socket, "messages were lost: connect again and read everything").await;
            }
            message = feeds.account.recv() => match message {
                Ok(m) if hears(&hold, &m) => {
                    let mut out = vec![];
                    if m.order > 0 {
                        // A candle comes after the ticks it is made of, and
                        // the end of a replay after its ticks.
                        let ticks = ticks_before(m.order, &mut next_tick, &mut feeds.ticks);
                        out.extend(ticks.filter(|t| hears(&hold, t)).map(|t| Message::Text(t.text.clone())));
                    }
                    out.push(Message::Text(m.text.clone()));
                    out
                }
                Ok(_) => vec![],
                Err(RecvError::Lagged(missed)) => {
                    tracing::warn!(missed, "an app connection fell behind; closing it");
                    return close(&mut socket, "fell behind: connect again and read everything").await;
                }
                Err(RecvError::Closed) => return,
            },
            _ = ping.tick() => vec![Message::Ping(Default::default())],
            message = socket.next() => match message {
                Some(Message::Text(text)) => answer(&text, st, &mut hold),
                Some(Message::Binary(_)) => vec![unreadable("send text, not binary")],
                Some(Message::Ping(_) | Message::Pong(_)) => vec![],
                Some(Message::Close(_)) | None => return,
            },
            tick = async {
                match next_tick.take() {
                    Some(tick) => Ok(tick),
                    None => feeds.ticks.recv().await,
                }
            } => match tick {
                Ok(m) if hears(&hold, &m) => vec![Message::Text(m.text.clone())],
                Ok(_) => vec![],
                Err(RecvError::Lagged(missed)) => {
                    tracing::debug!(missed, "an app connection missed old ticks");
                    vec![]
                }
                Err(RecvError::Closed) => return,
            },
        };
    }
}

async fn close(socket: &mut impl Socket, reason: &'static str) {
    let close = Message::Close(Some(CloseFrame {
        code: close_code::AGAIN,
        reason: reason.into(),
    }));
    let _ = timeout(SEND_LIMIT, socket.send(close)).await;
}

/// The waiting ticks sent before `order`. The first one after it is left in
/// `next`.
fn ticks_before(
    order: u64,
    next: &mut Option<Arc<live::Message>>,
    ticks: &mut Receiver<Arc<live::Message>>,
) -> impl Iterator<Item = Arc<live::Message>> {
    std::iter::from_fn(move || {
        while next.is_none() {
            match ticks.try_recv() {
                Ok(tick) => *next = Some(tick),
                // Old ticks may be missed.
                Err(TryRecvError::Lagged(_)) => {}
                Err(_) => return None,
            }
        }
        next.take_if(|tick| tick.order < order)
    })
}

fn hears(hold: &Hold, message: &live::Message) -> bool {
    message.key.as_ref().is_none_or(|key| hold.has(key))
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    Subscribe,
    Unsubscribe,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    action: Action,
    symbols: Vec<InstrumentKey>,
}

fn text(body: Value) -> Message {
    Message::Text(body.to_string().into())
}

fn unreadable(message: impl ToString) -> Message {
    text(json!({
        "type": "error",
        "status": "error",
        "code": "invalid_request",
        "message": message.to_string(),
    }))
}

/// Does what the client asks. The answer lists every symbol it now has;
/// after it come the last prices of the new ones.
fn answer(request: &str, st: &AppState, hold: &mut Hold) -> Vec<Message> {
    let Request { action, symbols } = match serde_json::from_str(request) {
        Ok(request) => request,
        Err(e) => return vec![unreadable(e)],
    };
    let keys = symbols
        .into_iter()
        .map(|k| InstrumentKey::new(k.exchange, k.symbol.trim().to_uppercase()));
    let (mut refused, mut last) = (vec![], vec![]);
    let kind = match action {
        Action::Unsubscribe => {
            keys.for_each(|key| hold.remove(&key));
            "unsubscribe"
        }
        Action::Subscribe => {
            let master = st.symbols.current();
            for key in keys {
                if hold.has(&key) {
                    continue;
                }
                let known = master.get(&key).is_some() || st.live.replays(&key);
                let code = if !known {
                    "unknown_symbol"
                } else if hold.keys().len() >= MAX_SYMBOLS {
                    "too_many_symbols"
                } else {
                    hold.add(key.clone());
                    last.extend(st.live.last(&key).map(Message::Text));
                    continue;
                };
                refused.push(json!({
                    "exchange": key.exchange,
                    "symbol": key.symbol,
                    "code": code,
                }));
            }
            "subscribe"
        }
    };
    let mut held: Vec<_> = hold.keys().iter().collect();
    held.sort_by_key(|key| key.to_string());
    let answer = json!({
        "type": kind,
        "status": "success",
        "symbols": held,
        "refused": refused,
    });
    [vec![text(answer)], last].concat()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::live::tests::{nse, tick};
    use crate::orders::tests::{keyed, read};
    use crate::tests::state;
    use axum::extract::FromRequestParts;
    use prism_core::{Instrument, InstrumentKind};
    use prism_symbols::{SymbolMaster, Symbols};
    use rust_decimal_macros::dec;
    use tokio::sync::mpsc;

    pub fn listed(symbols: impl IntoIterator<Item = String>) -> Symbols {
        let row = |(i, symbol): (usize, String)| Instrument {
            key: nse(&symbol),
            name: symbol,
            exchange_token: i.to_string(),
            isin: None,
            kind: InstrumentKind::Equity,
            expiry: None,
            strike: None,
            option_type: None,
            lot_size: 1,
            tick_size: dec!(0.05),
            nuvama_token: Some(format!("{i}_NSE")),
            dhan_security_id: Some(i.to_string()),
        };
        Symbols::new(SymbolMaster::new(
            symbols.into_iter().enumerate().map(row).collect(),
        ))
    }

    pub fn engine() -> Shared {
        Arc::new(AppState {
            symbols: listed(["INFY", "TCS"].map(str::to_owned)),
            ..state("key")
        })
    }

    struct Wire {
        incoming: mpsc::UnboundedReceiver<Message>,
        outgoing: mpsc::Sender<Message>,
    }

    impl Socket for Wire {
        async fn next(&mut self) -> Option<Message> {
            self.incoming.recv().await
        }
        async fn send(&mut self, message: Message) -> bool {
            self.outgoing.send(message).await.is_ok()
        }
    }

    /// The app's end of a connection.
    pub struct App {
        to: mpsc::UnboundedSender<Message>,
        from: mpsc::Receiver<Message>,
        pub served: tokio::task::JoinHandle<()>,
    }

    impl App {
        /// Connects; the wire holds `room` messages nobody has read.
        pub fn connect(st: &Shared, room: usize) -> Self {
            let (to, incoming) = mpsc::unbounded_channel();
            let (outgoing, from) = mpsc::channel(room);
            let (st, wire) = (st.clone(), Wire { incoming, outgoing });
            let served = tokio::spawn(async move { serve(wire, &st).await });
            Self { to, from, served }
        }

        pub fn say(&self, text: impl ToString) {
            let _ = self.to.send(Message::Text(text.to_string().into()));
        }

        /// The next message but pings, within five seconds.
        pub async fn message(&mut self) -> Option<Message> {
            loop {
                let next = timeout(Duration::from_secs(5), self.from.recv()).await;
                match next.ok().flatten()? {
                    Message::Ping(_) => {}
                    m => return Some(m),
                }
            }
        }

        pub async fn hear(&mut self) -> Value {
            match self.message().await {
                Some(Message::Text(text)) => serde_json::from_str(&text).unwrap(),
                other => panic!("no message: {other:?}"),
            }
        }

        pub async fn subscribe(&mut self, symbols: &[&str]) -> Value {
            self.say(request("subscribe", symbols));
            self.hear().await
        }
    }

    pub fn request(action: &str, symbols: &[&str]) -> Value {
        let symbols: Vec<_> = symbols.iter().map(|s| json!(nse(s))).collect();
        json!({ "action": action, "symbols": symbols })
    }

    #[tokio::test(start_paused = true)]
    async fn ticks_reach_only_their_subscribers() {
        let st = engine();
        let (mut a, mut b) = (App::connect(&st, 16), App::connect(&st, 16));
        let answer = a.subscribe(&["INFY"]).await;
        let taken = json!({
            "type": "subscribe",
            "status": "success",
            "symbols": [{ "exchange": "NSE", "symbol": "INFY" }],
            "refused": [],
        });
        assert_eq!(answer, taken);
        b.subscribe(&["INFY", "TCS"]).await;
        st.live.tick(&tick("TCS", dec!(3000.05)));
        st.live.tick(&tick("INFY", dec!(1500)));
        let infy = a.hear().await;
        let expected = json!({
            "type": "tick",
            "instrument": { "exchange": "NSE", "symbol": "INFY" },
            "ltp": "1500",
            "volume": 1200,
            "time": "2027-01-15T08:00:00Z",
            "previous_close": null,
            "replay": false,
        });
        assert_eq!(infy, expected);
        assert_eq!(b.hear().await["ltp"], "3000.05");
        assert_eq!(b.hear().await["ltp"], "1500");

        a.say(request("unsubscribe", &["INFY"]));
        let left = a.hear().await;
        assert_eq!(
            (&left["type"], &left["symbols"]),
            (&json!("unsubscribe"), &json!([]))
        );
        st.live.tick(&tick("INFY", dec!(1501)));
        assert_eq!(b.hear().await["ltp"], "1501");
        assert!(a.message().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_gets_the_status_first() {
        let st = engine();
        for halted in [true, false] {
            st.live
                .status(&json!({ "type": "status", "halted": halted }));
        }
        let mut app = App::connect(&st, 16);
        app.say(request("subscribe", &["INFY"]));
        let first = app.hear().await;
        assert_eq!(first, json!({ "type": "status", "halted": false }));
        assert_eq!(app.hear().await["type"], "subscribe");
    }

    #[tokio::test(start_paused = true)]
    async fn subscribing_answers_with_the_last_price() {
        let bus = Arc::new(prism_feed::FeedBus::default());
        bus.publish(tick("INFY", dec!(1512.35)));
        let st = Arc::new(AppState {
            symbols: listed(["INFY".to_owned()]),
            live: crate::live::Live::new(bus),
            ..state("key")
        });
        let mut app = App::connect(&st, 16);
        assert_eq!(app.subscribe(&["INFY"]).await["type"], "subscribe");
        let last = app.hear().await;
        assert_eq!(
            (&last["type"], &last["ltp"]),
            (&json!("tick"), &json!("1512.35"))
        );
        assert_eq!(last["volume"], Value::Null);
        app.subscribe(&["INFY"]).await;
        assert!(app.message().await.is_none(), "it had it already");
    }

    #[tokio::test(start_paused = true)]
    async fn candles_reach_only_their_subscribers() {
        let st = engine();
        let (mut a, mut b) = (App::connect(&st, 16), App::connect(&st, 16));
        a.subscribe(&["INFY"]).await;
        b.subscribe(&["TCS"]).await;
        let candle = prism_core::Candle {
            time: chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap(),
            open: dec!(1500),
            high: dec!(1502.5),
            low: dec!(1499),
            close: dec!(1501),
            volume: 700,
        };
        st.live.candle(&nse("INFY"), &candle);
        let expected = json!({
            "type": "candle",
            "instrument": { "exchange": "NSE", "symbol": "INFY" },
            "replay": false,
            "candle": {
                "timestamp": 1_800_000_000,
                "open": "1500", "high": "1502.5", "low": "1499", "close": "1501",
                "volume": 700,
            },
        });
        assert_eq!(a.hear().await, expected);
        assert!(b.message().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_replayed_symbol_not_listed_any_more_can_be_subscribed() {
        let st = engine();
        let mut app = App::connect(&st, 16);
        let refused = app.subscribe(&["OLD"]).await;
        assert_eq!(refused["refused"][0]["code"], "unknown_symbol");
        let replay = st.live.replayed(nse("OLD"));
        replay.start();
        replay.tick(&tick("OLD", dec!(42)));
        assert_eq!(app.subscribe(&["OLD"]).await["refused"], json!([]));
        let last = app.hear().await;
        assert_eq!(
            (&last["ltp"], &last["replay"]),
            (&json!("42"), &json!(true))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn one_bad_symbol_does_not_stop_the_others() {
        let st = engine();
        let mut app = App::connect(&st, 16);
        let answer = app.subscribe(&["NOPE", "infy"]).await;
        let infy = json!([{ "exchange": "NSE", "symbol": "INFY" }]);
        assert_eq!(answer["symbols"], infy, "case does not matter");
        let nope = json!([{ "exchange": "NSE", "symbol": "NOPE", "code": "unknown_symbol" }]);
        assert_eq!(answer["refused"], nope);
        assert_eq!(st.live.wanted(), [nse("INFY")]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_holds_500_symbols() {
        let names: Vec<_> = (0..501).map(|i| format!("S{i:03}")).collect();
        let st = Arc::new(AppState {
            symbols: listed(names.clone()),
            ..state("key")
        });
        let mut app = App::connect(&st, 16);
        let names: Vec<_> = names.iter().map(String::as_str).collect();
        let answer = app.subscribe(&names).await;
        assert_eq!(answer["symbols"].as_array().unwrap().len(), 500);
        assert_eq!(answer["refused"][0]["symbol"], "S500");
        assert_eq!(answer["refused"][0]["code"], "too_many_symbols");
        let again = app.subscribe(&["S000"]).await;
        assert_eq!(again["refused"], json!([]), "one it holds is no more");

        app.say(request("unsubscribe", &["S000"]));
        app.hear().await;
        let twice = app.subscribe(&["S500", "S500"]).await;
        assert_eq!(twice["symbols"].as_array().unwrap().len(), 500);
        assert_eq!(
            twice["refused"],
            json!([]),
            "named twice, it takes one place"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_candle_comes_after_its_ticks_and_before_later_ones() {
        let st = engine();
        let mut app = App::connect(&st, 16);
        app.subscribe(&["INFY"]).await;
        let replay = st.live.replayed(nse("INFY"));
        replay.start();
        let candle = prism_core::Candle {
            time: chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap(),
            open: dec!(1),
            high: dec!(2),
            low: dec!(1),
            close: dec!(2),
            volume: 7,
        };
        // All before the connection gets to run.
        replay.tick(&tick("INFY", dec!(1)));
        replay.tick(&tick("INFY", dec!(2)));
        replay.candle(&candle);
        replay.tick(&tick("INFY", dec!(3)));
        replay.tick(&tick("INFY", dec!(4)));
        replay.candle(&candle);
        let mut heard = vec![];
        for _ in 0..6 {
            let m = app.hear().await;
            heard.push(m["ltp"].as_str().unwrap_or("candle").to_owned());
        }
        assert_eq!(heard, ["1", "2", "candle", "3", "4", "candle"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_status_comes_after_the_ticks_before_it() {
        let st = engine();
        let mut app = App::connect(&st, 16);
        app.subscribe(&["INFY"]).await;
        let replay = st.live.replayed(nse("INFY"));
        replay.start();
        replay.tick(&tick("INFY", dec!(1)));
        replay.end();
        st.live.status(&json!({ "type": "status" }));
        st.live.tick(&tick("INFY", dec!(2)));
        let mut heard = vec![];
        for _ in 0..3 {
            let m = app.hear().await;
            heard.push(m["ltp"].as_str().unwrap_or("status").to_owned());
        }
        assert_eq!(heard, ["1", "status", "2"]);
    }

    #[tokio::test(start_paused = true)]
    async fn unreadable_messages_get_an_error_and_stay_connected() {
        let mut app = App::connect(&engine(), 16);
        for bad in [
            "{",
            "{}",
            r#"{"action":"buy","symbols":[]}"#,
            r#"{"action":"subscribe"}"#,
            r#"{"action":"subscribe","symbols":[],"mode":"Depth"}"#,
        ] {
            app.say(bad);
            let answer = app.hear().await;
            assert_eq!(answer["type"], "error", "{bad}");
            assert_eq!(answer["status"], "error");
            assert_eq!(answer["code"], "invalid_request");
            assert!(answer["message"].is_string());
        }
        app.to.send(Message::Binary(vec![1].into())).unwrap();
        assert_eq!(app.hear().await["type"], "error");
        assert_eq!(app.subscribe(&["INFY"]).await["type"], "subscribe");
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_that_stops_reading_is_closed() {
        let st = engine();
        let (mut frozen, mut other) = (App::connect(&st, 1), App::connect(&st, 16));
        frozen.subscribe(&["INFY"]).await;
        other.subscribe(&["INFY"]).await;
        let start = tokio::time::Instant::now();
        for _ in 0..3 {
            st.live.tick(&tick("INFY", dec!(1500)));
        }
        assert_eq!(start.elapsed(), Duration::ZERO, "nobody waited");
        for _ in 0..3 {
            assert_eq!(other.hear().await["ltp"], "1500");
        }
        tokio::time::sleep(Duration::from_secs(9)).await;
        assert!(!frozen.served.is_finished());
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(frozen.served.is_finished());
        assert_eq!(st.live.wanted(), [nse("INFY")], "the other one's");
        assert_eq!(st.live.clients(), 1);
        assert!(!other.served.is_finished());
    }

    #[tokio::test(start_paused = true)]
    async fn missed_ticks_are_skipped_but_a_missed_order_closes() {
        let st = engine();
        let mut app = App::connect(&st, 1);
        app.subscribe(&["INFY"]).await;
        for i in 1..=5000 {
            st.live.tick(&tick("INFY", i.into()));
        }
        let first = app.hear().await;
        assert_eq!(first["ltp"], "905", "the oldest still held");
        let mut last = first;
        for _ in 905..5000 {
            last = app.hear().await;
        }
        assert_eq!(last["ltp"], "5000");

        for _ in 0..1100 {
            st.live.account(&json!({ "type": "order" }));
        }
        match app.message().await {
            Some(Message::Close(Some(frame))) => assert_eq!(frame.code, close_code::AGAIN),
            other => panic!("not closed: {other:?}"),
        }
        app.served.await.unwrap();
    }

    #[tokio::test]
    async fn a_wrong_key_is_401_before_anything_else() {
        let st = engine();
        for (key, status, code) in [
            ("wrong", 401, "invalid_api_key"),
            ("key", 400, "invalid_request"),
        ] {
            let (mut parts, ()) = axum::http::Request::get("/ws")
                .body(())
                .unwrap()
                .into_parts();
            let ws = WebSocketUpgrade::from_request_parts(&mut parts, &()).await;
            let answer = upgrade(State(st.clone()), keyed(key), ws).await;
            let (got, body) = read(answer).await;
            assert_eq!((got, &body["code"]), (status, &json!(code)));
        }
    }
}
