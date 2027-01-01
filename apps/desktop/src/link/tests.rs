//! The link against stand-in engines on free ports, in this process and in
//! one of its own. Nothing here touches the keychain or port 5005.

use std::io::Read as _;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::extract::Request;
use axum::extract::ws::{Message as Sent, WebSocketUpgrade};
use axum::http::HeaderMap;
use axum::response::IntoResponse as _;
use axum::routing::get;
use axum::{Json, Router};
use prism_core::Exchange;
use tokio::sync::broadcast;

use super::*;

const LONG: Duration = Duration::from_secs(20);

/// An engine as far as the app can tell.
pub(crate) struct StandIn {
    pub(crate) port: u16,
    /// Every `/ws` request's key.
    keys: Arc<Mutex<Vec<String>>>,
    /// Every message the app sent.
    heard: mpsc::UnboundedReceiver<Value>,
    /// Sends a message to every open connection.
    say: broadcast::Sender<String>,
    /// Every request but `/health` and `/ws`: method, path, key and body.
    requests: mpsc::UnboundedReceiver<(String, String, String, Value)>,
    /// Changing it closes the open connections.
    drop_them: watch::Sender<()>,
    server: tokio::task::JoinHandle<()>,
}

pub(crate) async fn stand_in(port: u16, name: &'static str) -> StandIn {
    let keys = Arc::new(Mutex::new(vec![]));
    let (hear, heard) = mpsc::unbounded_channel();
    let (drop_them, dropped) = watch::channel(());
    let (say, _) = broadcast::channel::<String>(16);
    let (request, requests) = mpsc::unbounded_channel();
    let seen = keys.clone();
    let saying = say.clone();
    let ws = move |headers: HeaderMap, ws: WebSocketUpgrade| async move {
        let key = headers.get("x-api-key").map(|k| k.to_str().unwrap());
        let key = key.unwrap_or_default().to_owned();
        seen.lock().unwrap().push(key.clone());
        if key != "right" {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        let mut said = saying.subscribe();
        ws.on_upgrade(move |mut socket| async move {
            let mut dropped = dropped.clone();
            dropped.mark_unchanged();
            loop {
                tokio::select! {
                    _ = dropped.changed() => return,
                    Ok(text) = said.recv() => {
                        socket.send(Sent::Text(text.into())).await.ok();
                    }
                    message = socket.recv() => match message {
                        Some(Ok(Sent::Text(text))) => {
                            hear.send(serde_json::from_str(&text).unwrap()).ok();
                        }
                        Some(Ok(_)) => {}
                        _ => return,
                    }
                }
            }
        })
    };
    let rest = move |ask: Request| async move {
        let key = ask.headers().get("x-api-key").map(|k| k.to_str().unwrap());
        let key = key.unwrap_or_default().to_owned();
        let (method, path) = (ask.method().to_string(), ask.uri().to_string());
        let body = axum::body::to_bytes(ask.into_body(), usize::MAX);
        let body = serde_json::from_slice(&body.await.unwrap()).unwrap_or_default();
        request.send((method, path.clone(), key, body)).ok();
        match path.as_str() {
            "/slow" => {
                sleep(LONG).await;
                StatusCode::OK.into_response()
            }
            "/refused" => {
                let body = json!({ "code": "open_orders", "open_orders": 3 });
                (StatusCode::CONFLICT, Json(body)).into_response()
            }
            _ => Json(json!({ "status": "success" })).into_response(),
        }
    };
    let app = Router::new()
        .route(
            "/health",
            get(move || async move { Json(json!({ "name": name })) }),
        )
        .route("/ws", get(ws))
        .fallback(rest);
    // A port that was in use a moment ago may need another try.
    let mut listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await;
    for _ in 0..50 {
        if listener.is_ok() {
            break;
        }
        sleep(Duration::from_millis(20)).await;
        listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await;
    }
    let listener = listener.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    StandIn {
        port,
        keys,
        heard,
        say,
        requests,
        drop_them,
        server,
    }
}

impl StandIn {
    pub(crate) async fn hears(&mut self) -> Value {
        timeout(LONG, self.heard.recv()).await.unwrap().unwrap()
    }

    async fn end(self) {
        self.server.abort();
        self.server.await.ok();
        self.drop_them.send(()).ok();
    }
}

/// A port for an engine that starts later. The system could give one it picks
/// itself to another test meanwhile, so these are from below its range, and
/// each only once.
fn free_port() -> u16 {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    // Two runs of the tests at once begin at different places.
    let first = std::process::id() as usize * 97;
    loop {
        let next = first + NEXT.fetch_add(1, Ordering::SeqCst);
        let port = 20_000 + (next % 12_000) as u16;
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
}

/// A running link and what it did.
struct Linked {
    dir: tempfile::TempDir,
    commands: mpsc::UnboundedSender<Command>,
    asks: mpsc::UnboundedSender<Ask>,
    wanted: watch::Sender<Wanted>,
    reports: mpsc::UnboundedReceiver<Report>,
    keys_read: Arc<AtomicUsize>,
    launched: Arc<AtomicUsize>,
}

fn link(port: u16, key: Answer<&'static str>, engine: Option<&'static str>) -> Linked {
    let read = move || key.clone().map(SecretString::from);
    link_with(port, read, engine, quick())
}

fn quick() -> Times {
    Times {
        retry: Duration::from_millis(30),
        answer: Duration::from_millis(500),
        gone: Duration::from_millis(300),
        silent: Duration::from_millis(1500),
        quiet: LONG,
        stop: Duration::from_secs(3),
    }
}

fn link_with(
    port: u16,
    key: impl Fn() -> Answer<SecretString> + Send + Sync + 'static,
    engine: Option<&'static str>,
    times: Times,
) -> Linked {
    let dir = tempfile::tempdir().unwrap();
    let (keys_read, launched) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (commands, commands_rx) = mpsc::unbounded_channel();
    let (wanted, wanted_rx) = watch::channel(Wanted::new());
    let (asks, asks_rx) = mpsc::unbounded_channel();
    let (reports_tx, reports) = mpsc::unbounded_channel();
    let (reads, launches) = (keys_read.clone(), launched.clone());
    let done = dir.path().join("done");
    let config = Config {
        port,
        key: Arc::new(move || {
            reads.fetch_add(1, Ordering::SeqCst);
            key()
        }),
        launch: Arc::new(move || {
            launches.fetch_add(1, Ordering::SeqCst);
            let mode = engine.ok_or("there is none")?;
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", "link::tests::stand_in_process"])
                .args(["--ignored", "--nocapture"])
                .env("PRISM_TEST_MODE", mode)
                .env("PRISM_TEST_PORT", port.to_string())
                .env("PRISM_TEST_DONE", &done);
            Ok(command)
        }),
        log: dir.path().join("engine.log"),
        times,
    };
    tokio::spawn(run(config, commands_rx, asks_rx, wanted_rx, reports_tx));
    Linked {
        dir,
        commands,
        asks,
        wanted,
        reports,
        keys_read,
        launched,
    }
}

impl Linked {
    async fn report(&mut self) -> Report {
        timeout(LONG, self.reports.recv())
            .await
            .expect("a report")
            .expect("a running link")
    }

    async fn next(&mut self) -> Status {
        match self.report().await {
            Report::Status(status) => status,
            other => panic!("{other:?}"),
        }
    }

    fn ask(&self, path: &str, wait: Duration) -> oneshot::Receiver<Answered> {
        let (answer, answered) = oneshot::channel();
        let ask = Ask {
            method: Method::PUT,
            path: path.into(),
            body: Some(json!({ "a": 1 })),
            wait,
            answer,
        };
        self.asks.send(ask).ok().unwrap();
        answered
    }

    async fn reason(&mut self) -> String {
        match self.next().await {
            Status::NotRunning(reason) => reason,
            other => panic!("{other:?}"),
        }
    }

    /// No change for a good while.
    async fn stays(&mut self) {
        let next = timeout(Duration::from_millis(400), self.reports.recv()).await;
        assert!(next.is_err(), "{next:?}");
    }

    fn did(&self) -> (usize, usize) {
        let count = |n: &AtomicUsize| n.load(Ordering::SeqCst);
        (count(&self.keys_read), count(&self.launched))
    }

    fn want(&self, symbols: &[&str]) {
        let wanted = symbols.iter().map(|s| (key_of(s), 1)).collect();
        self.wanted.send_replace(wanted);
    }

    async fn stop(&self) {
        let (done, stopped) = std::sync::mpsc::channel();
        self.commands.send(Command::Stop(done)).ok().unwrap();
        tokio::task::spawn_blocking(move || stopped.recv_timeout(LONG).unwrap())
            .await
            .unwrap();
    }

    fn file(&self, name: &str) -> Option<String> {
        fs::read_to_string(self.dir.path().join(name)).ok()
    }
}

fn key_of(symbol: &str) -> InstrumentKey {
    InstrumentKey::new(Exchange::Nse, symbol)
}

/// What the app asks for: the action and the symbols, sorted.
pub(crate) fn asked(message: &Value) -> (String, Vec<String>) {
    let symbols = message["symbols"].as_array().unwrap();
    let mut symbols: Vec<_> = symbols
        .iter()
        .map(|s| {
            serde_json::from_value::<InstrumentKey>(s.clone())
                .unwrap()
                .symbol
        })
        .collect();
    symbols.sort();
    (message["action"].as_str().unwrap().into(), symbols)
}

#[tokio::test]
async fn a_running_engine_is_used() {
    let engine = stand_in(0, "prism-engine").await;
    let mut link = link(engine.port, Ok("right"), None);
    assert_eq!(link.next().await, Status::Starting);
    assert_eq!(link.next().await, Status::Connected);
    assert_eq!(*engine.keys.lock().unwrap(), ["right"]);
    assert_eq!(link.did(), (1, 0));
    link.stays().await;
}

#[tokio::test]
async fn another_program_on_the_port_gets_no_key() {
    let other = stand_in(0, "something-else").await;
    let mut link = link(other.port, Ok("right"), Some("serve"));
    assert_eq!(link.next().await, Status::Starting);
    assert!(link.reason().await.contains(&other.port.to_string()));
    link.stays().await;
    assert_eq!(link.did(), (0, 0));
    assert!(other.keys.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_program_that_never_answers_is_not_an_engine() {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let mut link = link(
        listener.local_addr().unwrap().port(),
        Ok("right"),
        Some("serve"),
    );
    assert_eq!(link.next().await, Status::Starting);
    assert!(link.reason().await.contains("does not answer"));
    assert_eq!(link.did(), (0, 0));
}

#[tokio::test]
async fn symbols_are_asked_for_together_and_again_after_a_drop() {
    let mut engine = stand_in(0, "prism-engine").await;
    let mut link = link(engine.port, Ok("right"), None);
    link.want(&["TCS", "INFY"]);
    let both = ("subscribe".into(), vec!["INFY".into(), "TCS".into()]);
    assert_eq!(asked(&engine.hears().await), both);
    link.want(&["INFY", "SBIN"]);
    let first = asked(&engine.hears().await);
    let second = asked(&engine.hears().await);
    assert_eq!(first, ("unsubscribe".into(), vec!["TCS".into()]));
    assert_eq!(second, ("subscribe".into(), vec!["SBIN".into()]));
    // Needed twice is still one subscription.
    link.wanted
        .send_modify(|w| *w.get_mut(&key_of("SBIN")).unwrap() += 1);

    engine.drop_them.send(()).unwrap();
    for status in [
        Status::Starting,
        Status::Connected,
        Status::Reconnecting,
        Status::Connected,
    ] {
        assert_eq!(link.next().await, status);
    }
    let both = ("subscribe".into(), vec!["INFY".into(), "SBIN".into()]);
    assert_eq!(asked(&engine.hears().await), both);
    assert_eq!(link.did(), (1, 0), "the key is read once");
}

/// The engine's answer to a subscribe.
fn answered(symbols: &[&str], refused: &[(&str, &str)]) -> String {
    let refused = refused
        .iter()
        .map(|(symbol, code)| json!({ "exchange": "NSE", "symbol": symbol, "code": code }));
    json!({
        "type": "subscribe",
        "status": "success",
        "symbols": symbols.iter().map(|s| key_of(s)).collect::<Vec<_>>(),
        "refused": refused.collect::<Vec<_>>(),
    })
    .to_string()
}

#[tokio::test]
async fn refused_symbols_are_asked_for_again_with_a_new_symbol_list() {
    let mut engine = stand_in(0, "prism-engine").await;
    let mut link = link(engine.port, Ok("right"), None);
    // As many symbols each time: only the download tells the lists apart.
    let said = |downloaded_at: Option<&str>| {
        let mut status = a_status(false);
        status["symbols"]["downloaded_at"] = json!(downloaded_at);
        status.to_string()
    };
    link.want(&["INFY", "TCS"]);
    engine.hears().await;
    while link.next().await != Status::Connected {}
    engine.say.send(said(None)).unwrap();
    assert!(matches!(link.report().await, Report::State(_)));
    let both = [("INFY", "unknown_symbol"), ("TCS", "unknown_symbol")];
    engine.say.send(answered(&[], &both)).unwrap();
    let refused = |of: &[&str]| {
        let refused = of.iter().map(|s| (key_of(s), "unknown_symbol".into()));
        Report::Refused(refused.collect())
    };
    assert_eq!(link.report().await, refused(&["INFY", "TCS"]));
    // The same list: asking would change nothing.
    engine.say.send(said(None)).unwrap();
    assert!(matches!(link.report().await, Report::State(_)));
    link.stays().await;
    assert!(engine.heard.try_recv().is_err());

    let today = Some("2026-12-30T02:30:05Z");
    engine.say.send(said(today)).unwrap();
    assert!(matches!(link.report().await, Report::State(_)));
    let both = ("subscribe".into(), vec!["INFY".into(), "TCS".into()]);
    assert_eq!(asked(&engine.hears().await), both);
    let one = [("TCS", "unknown_symbol")];
    engine.say.send(answered(&["INFY"], &one)).unwrap();
    assert_eq!(link.report().await, refused(&["TCS"]));
}

#[tokio::test]
async fn a_symbol_without_room_is_asked_for_when_another_goes() {
    let no_room = answered(&["INFY"], &[("TCS", TOO_MANY)]);
    let gone = answered(&[], &[]).replace("subscribe", "unsubscribe");
    // The refusal may still be on its way when the other one goes.
    for late in [false, true] {
        let mut engine = stand_in(0, "prism-engine").await;
        let mut link = link(engine.port, Ok("right"), None);
        link.want(&["INFY", "TCS"]);
        engine.hears().await;
        while link.next().await != Status::Connected {}
        if !late {
            engine.say.send(no_room.clone()).unwrap();
            assert!(matches!(link.report().await, Report::Refused(_)));
        }
        link.want(&["TCS"]);
        let first = asked(&engine.hears().await);
        assert_eq!(first, ("unsubscribe".into(), vec!["INFY".into()]));
        if late {
            engine.say.send(no_room.clone()).unwrap();
        }
        engine.say.send(gone.clone()).unwrap();
        let second = asked(&engine.hears().await);
        assert_eq!(second, ("subscribe".into(), vec!["TCS".into()]));
    }
}

#[tokio::test]
async fn a_refused_contract_is_asked_for_again_when_it_is_replayed() {
    let mut engine = stand_in(0, "prism-engine").await;
    let mut link = link(engine.port, Ok("right"), None);
    link.want(&["OLDFUT"]);
    engine.hears().await;
    while link.next().await != Status::Connected {}
    engine.say.send(a_status(false).to_string()).unwrap();
    assert!(matches!(link.report().await, Report::State(_)));
    let refused = [("OLDFUT", "unknown_symbol")];
    engine.say.send(answered(&[], &refused)).unwrap();
    assert!(matches!(link.report().await, Report::Refused(_)));

    let mut replaying = a_status(false);
    replaying["replay"] = json!({ "state": "playing", "instrument": key_of("OLDFUT") });
    engine.say.send(replaying.to_string()).unwrap();
    let again = ("subscribe".into(), vec!["OLDFUT".into()]);
    assert_eq!(asked(&engine.hears().await), again);
}

#[tokio::test]
async fn a_price_reaches_the_app() {
    let engine = stand_in(0, "prism-engine").await;
    let mut link = link(engine.port, Ok("right"), None);
    while link.next().await != Status::Connected {}
    let tick = json!({
        "type": "tick",
        "instrument": { "exchange": "NSE", "symbol": "INFY" },
        "ltp": "1098.40",
        "volume": null,
        "time": "2026-12-30T04:00:00Z",
        "previous_close": "1088.50",
        "replay": false,
    });
    engine.say.send(tick.to_string()).unwrap();
    let Report::Tick {
        tick: heard,
        replay: false,
    } = link.report().await
    else {
        panic!("not a tick");
    };
    assert_eq!(heard.instrument, key_of("INFY"));
    assert_eq!(heard.ltp.to_string(), "1098.40");
    assert_eq!(heard.previous_close.unwrap().to_string(), "1088.50");
}

#[tokio::test]
async fn an_engine_that_went_away_is_not_running_until_it_is_back() {
    let engine = stand_in(0, "prism-engine").await;
    let port = engine.port;
    let mut link = link(port, Ok("right"), Some("serve"));
    assert_eq!(link.next().await, Status::Starting);
    assert_eq!(link.next().await, Status::Connected);
    engine.end().await;
    assert_eq!(link.next().await, Status::Reconnecting);
    assert!(link.reason().await.contains("stopped"));
    link.stays().await;
    assert_eq!(link.did(), (1, 0), "not restarted by itself");

    let _engine = stand_in(port, "prism-engine").await;
    assert_eq!(link.next().await, Status::Connected);
    assert_eq!(link.did(), (1, 0));
}

#[tokio::test]
async fn a_refused_key_is_not_tried_for_ever() {
    let engine = stand_in(0, "prism-engine").await;
    let mut link = link(engine.port, Ok("wrong"), None);
    assert_eq!(link.next().await, Status::Starting);
    assert!(link.reason().await.contains("key"));
    link.stays().await;
    assert_eq!(engine.keys.lock().unwrap().len(), 1);
    link.commands.send(Command::Start).ok().unwrap();
    assert_eq!(link.next().await, Status::Starting);
    link.reason().await;
    // It may have changed meanwhile.
    assert_eq!(link.did(), (2, 0));
}

#[tokio::test]
async fn a_refused_keychain_is_asked_once() {
    let engine = stand_in(0, "prism-engine").await;
    let mut link = link(engine.port, Err("you said no".into()), None);
    assert_eq!(link.next().await, Status::Starting);
    assert!(link.reason().await.contains("you said no"));
    link.stays().await;
    assert_eq!(link.did(), (1, 0));
    assert!(engine.keys.lock().unwrap().is_empty());
}

fn a_status(halted: bool) -> Value {
    json!({
        "type": "status",
        "orders_to": "paper",
        "active": null,
        "paper_mode": false,
        "halted": halted,
        "halts": 0,
        "replay": { "state": "off" },
        "brokers": [{ "broker": "paper", "session": "logged_in" }],
        "symbols": { "count": 0, "downloaded_at": null, "error": null },
        "watchlists": 0,
    })
}

#[tokio::test]
async fn the_status_reaches_the_app() {
    let engine = stand_in(0, "prism-engine").await;
    let mut link = link(engine.port, Ok("right"), None);
    while link.next().await != Status::Connected {}
    engine.say.send(a_status(false).to_string()).unwrap();
    let kill = json!({ "type": "risk", "event": "kill_switch", "halted": true, "halts": 1 });
    engine.say.send(kill.to_string()).unwrap();
    let state = EngineState::read(&a_status(false)).unwrap();
    assert_eq!(link.report().await, Report::State(state));
    assert_eq!(
        link.report().await,
        Report::KillSwitch {
            halted: true,
            halts: 1
        }
    );
}

#[tokio::test]
async fn a_message_it_does_not_know_is_skipped() {
    let engine = stand_in(0, "prism-engine").await;
    let mut link = link(engine.port, Ok("right"), None);
    while link.next().await != Status::Connected {}
    let limit = json!({ "type": "risk", "event": "limit", "message": "too much" });
    let new = json!({ "type": "new" });
    for text in [new.to_string(), "{".into(), limit.to_string()] {
        engine.say.send(text).unwrap();
    }
    engine.say.send(a_status(true).to_string()).unwrap();
    let state = EngineState::read(&a_status(true)).unwrap();
    assert_eq!(link.report().await, Report::State(state));
    link.stays().await;
}

#[tokio::test]
async fn a_status_it_cannot_read_is_told() {
    let engine = stand_in(0, "prism-engine").await;
    let mut link = link(engine.port, Ok("right"), None);
    while link.next().await != Status::Connected {}
    let mut old = a_status(false);
    old.as_object_mut().unwrap().remove("active");
    engine.say.send(old.to_string()).unwrap();
    assert_eq!(link.report().await, Report::Unreadable);
    link.stays().await;
}

#[tokio::test]
async fn a_request_carries_the_key_and_gets_the_answer() {
    let mut engine = stand_in(0, "prism-engine").await;
    let mut link = link(engine.port, Ok("right"), None);
    while link.next().await != Status::Connected {}
    let reply = link.ask("/some/path?a=b", LONG).await.unwrap().unwrap();
    assert_eq!(reply.status, 200);
    assert_eq!(reply.body, json!({ "status": "success" }));
    let heard = engine.requests.recv().await.unwrap();
    let sent = ("PUT", "/some/path?a=b", "right", json!({ "a": 1 }));
    assert_eq!((&*heard.0, &*heard.1, &*heard.2, heard.3), sent);
    let refused = link.ask("/refused", LONG).await.unwrap().unwrap();
    assert_eq!(
        (refused.status, &refused.body["open_orders"]),
        (409, &json!(3))
    );
}

#[tokio::test]
async fn a_slow_answer_holds_up_nothing() {
    let engine = stand_in(0, "prism-engine").await;
    let mut link = link(engine.port, Ok("right"), None);
    while link.next().await != Status::Connected {}
    let mut slow = link.ask("/slow", Duration::from_millis(600));
    engine.say.send(a_status(false).to_string()).unwrap();
    assert!(matches!(link.report().await, Report::State(_)));
    assert!(link.ask("/fast", LONG).await.unwrap().is_ok());
    assert!(slow.try_recv().is_err(), "it is still waiting");
    assert_eq!(slow.await.unwrap(), Err(AskError::NoAnswer));
    // The connection is still the first one.
    link.stays().await;
}

#[tokio::test]
async fn a_request_is_never_sent_later() {
    let engine = stand_in(0, "prism-engine").await;
    let port = engine.port;
    let mut link = link(port, Ok("right"), None);
    while link.next().await != Status::Connected {}
    engine.end().await;
    assert_eq!(link.next().await, Status::Reconnecting);
    let refused = link.ask("/late", LONG).await.unwrap();
    assert_eq!(refused, Err(AskError::NotConnected));

    let mut engine = stand_in(port, "prism-engine").await;
    while link.next().await != Status::Connected {}
    link.stays().await;
    assert!(engine.requests.try_recv().is_err());
}

#[tokio::test]
async fn a_request_after_start_is_refused_until_it_is_connected_again() {
    let mut engine = stand_in(0, "prism-engine").await;
    let mut link = link(engine.port, Ok("right"), None);
    while link.next().await != Status::Connected {}
    link.commands.send(Command::Start).ok().unwrap();
    let refused = link.ask("/early", LONG).await.unwrap();
    assert_eq!(refused, Err(AskError::NotConnected));
    while link.next().await != Status::Connected {}
    assert!(engine.requests.try_recv().is_err());
}

/// Not a test of its own: the engine that the tests below start.
#[test]
#[ignore = "started by other tests"]
fn stand_in_process() {
    let Ok(mode) = std::env::var("PRISM_TEST_MODE") else {
        return;
    };
    let port = std::env::var("PRISM_TEST_PORT").unwrap().parse().unwrap();
    if mode == "fail" {
        eprintln!("Error: the disk is full\n\nCaused by: tests");
        std::process::exit(1);
    }
    let done = PathBuf::from(std::env::var("PRISM_TEST_DONE").unwrap());
    fs::write(done.with_file_name("pid"), std::process::id().to_string()).ok();
    let hangs = mode == "hang";
    let long_save = mode == "long save";
    std::thread::spawn(move || {
        if hangs {
            return;
        }
        std::io::stdin().read_to_end(&mut vec![]).unwrap();
        // Saving takes a moment, or as long as the engine allows itself.
        let saving = if long_save { 6_000 } else { 150 };
        std::thread::sleep(Duration::from_millis(saving));
        fs::write(done, "saved").ok();
        std::process::exit(0);
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        if mode == "slow" {
            let busy = tokio::net::TcpListener::bind(("127.0.0.1", port));
            let busy = busy.await.unwrap();
            // Longer than a program that is not ours would get.
            sleep(Duration::from_millis(2500)).await;
            drop(busy);
        }
        let mut engine = stand_in(port, "prism-engine").await;
        if hangs {
            // Works until the first message, then does nothing at all.
            engine.hears().await;
            std::thread::sleep(LONG);
            std::process::exit(1);
        }
        engine.server.await.unwrap();
    });
}

#[tokio::test]
async fn no_engine_starts_one_and_stop_waits_for_it() {
    let mut link = link(free_port(), Ok("right"), Some("serve"));
    assert_eq!(link.next().await, Status::Starting);
    assert_eq!(link.next().await, Status::Connected);
    assert_eq!(link.did(), (1, 1));
    assert_eq!(link.file("done"), None);
    link.stop().await;
    assert_eq!(link.file("done").as_deref(), Some("saved"));
}

#[tokio::test]
async fn an_engine_that_saves_for_long_is_not_killed() {
    // Open requests get 3 s and the last ticks 2 s. The save comes after.
    let read = || Ok("right".to_owned().into());
    let times = Times {
        stop: Times::default().stop,
        ..quick()
    };
    let mut link = link_with(free_port(), read, Some("long save"), times);
    while link.next().await != Status::Connected {}
    link.stop().await;
    assert_eq!(link.file("done").as_deref(), Some("saved"));
}

#[tokio::test]
async fn an_engine_stops_when_the_link_is_gone() {
    let mut link = link(free_port(), Ok("right"), Some("serve"));
    while link.next().await != Status::Connected {}
    let Linked { dir, commands, .. } = link;
    // What the system does when the app crashes.
    drop(commands);
    let done = dir.path().join("done");
    timeout(LONG, async {
        while !done.exists() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn stop_leaves_an_engine_started_by_hand_alone() {
    let engine = stand_in(0, "prism-engine").await;
    let mut link = link(engine.port, Ok("right"), None);
    while link.next().await != Status::Connected {}
    link.stop().await;
    assert!(!engine.server.is_finished());
}

#[tokio::test]
async fn a_slow_start_is_still_one_start() {
    let mut link = link(free_port(), Ok("right"), Some("slow"));
    assert_eq!(link.next().await, Status::Starting);
    assert_eq!(link.next().await, Status::Connected);
    assert_eq!(link.did(), (1, 1));
    link.stop().await;
}

#[tokio::test]
async fn an_engine_that_fails_says_why() {
    let mut link = link(free_port(), Ok("right"), Some("fail"));
    assert_eq!(link.next().await, Status::Starting);
    assert_eq!(link.reason().await, "the disk is full");
    link.stays().await;
    assert_eq!(link.did(), (0, 1));
    let log = link.file("engine.log").unwrap();
    assert!(log.contains("the disk is full"));

    fs::write(link.dir.path().join("engine.log"), "the first").unwrap();
    link.commands.send(Command::Start).ok().unwrap();
    assert_eq!(link.next().await, Status::Starting);
    assert_eq!(link.reason().await, "the disk is full");
    assert_eq!(link.did(), (0, 2));
    assert_eq!(link.file("engine.old.log").as_deref(), Some("the first"));
}

#[tokio::test]
async fn an_engine_that_hangs_can_be_replaced() {
    let read = || Ok("right".to_owned().into());
    let port = free_port();
    let times = Times {
        quiet: Duration::from_millis(500),
        ..quick()
    };
    let mut link = link_with(port, read, Some("hang"), times);
    link.want(&["INFY"]);
    assert_eq!(link.next().await, Status::Starting);
    assert_eq!(link.next().await, Status::Connected);
    assert_eq!(link.next().await, Status::Reconnecting);
    assert!(link.reason().await.contains("does not answer"));
    assert_eq!(link.did(), (1, 1), "not replaced by itself");
    let first = link.file("pid");

    link.commands.send(Command::Start).ok().unwrap();
    assert_eq!(link.next().await, Status::Starting);
    assert_eq!(link.next().await, Status::Connected);
    assert_eq!(link.did(), (1, 2));
    assert_ne!(link.file("pid"), first);

    // It hangs again. Closing the app must not leave it on the port.
    assert_eq!(link.next().await, Status::Reconnecting);
    link.stop().await;
    assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_err());
}

#[tokio::test]
async fn an_engine_that_hangs_is_reported_after_one_limit_not_two() {
    let read = || Ok("right".to_owned().into());
    let limit = Duration::from_secs(4);
    let times = Times {
        quiet: limit,
        silent: limit,
        ..quick()
    };
    let mut link = link_with(free_port(), read, Some("hang"), times);
    while link.next().await != Status::Connected {}
    // It hangs from this message on.
    link.want(&["INFY"]);
    let asked = Instant::now();
    assert_eq!(link.next().await, Status::Reconnecting);
    assert!(link.reason().await.contains("does not answer"));
    let waited = asked.elapsed();
    assert!(waited < limit * 2, "{waited:?}");
    link.stop().await;
}

#[tokio::test]
async fn a_connection_with_nothing_to_say_is_kept() {
    // This engine sends nothing by itself, not even a ping.
    let engine = stand_in(0, "prism-engine").await;
    let read = || Ok("right".to_owned().into());
    let times = Times {
        quiet: Duration::from_millis(300),
        silent: Duration::from_millis(900),
        ..quick()
    };
    let mut link = link_with(engine.port, read, None, times);
    while link.next().await != Status::Connected {}
    let next = timeout(Duration::from_secs(2), link.reports.recv()).await;
    assert!(next.is_err(), "{next:?}");
}

#[test]
fn no_two_tests_get_the_same_port() {
    let ports: HashSet<_> = (0..300).map(|_| free_port()).collect();
    assert_eq!(ports.len(), 300);
}

#[tokio::test]
async fn start_leaves_a_working_engine_alone() {
    let mut link = link(free_port(), Err("you said no".into()), Some("serve"));
    assert_eq!(link.next().await, Status::Starting);
    assert!(link.reason().await.contains("you said no"));
    let first = link.file("pid");
    link.commands.send(Command::Start).ok().unwrap();
    assert_eq!(link.next().await, Status::Starting);
    link.reason().await;
    assert_eq!(link.did(), (2, 1));
    assert_eq!(link.file("pid"), first);
    link.stop().await;
}

/// Closing a terminal ends everything in its group at once, so the engine
/// would have no time to save.
#[cfg(unix)]
#[tokio::test]
async fn the_engine_outlives_the_apps_terminal() {
    let mut link = link(free_port(), Ok("right"), Some("serve"));
    while link.next().await != Status::Connected {}
    let pid = link.file("pid").unwrap();
    let ps = std::process::Command::new("ps")
        .args(["-o", "pgid=", "-p", &pid])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8(ps.stdout).unwrap().trim(), pid);
    link.stop().await;
}

#[tokio::test]
async fn an_open_keychain_question_shows_as_starting() {
    let (answer, asked) = std::sync::mpsc::channel::<()>();
    let asked = Mutex::new(asked);
    let read = move || {
        asked.lock().unwrap().recv().ok();
        Ok("right".to_owned().into())
    };
    let port = free_port();
    let mut link = link_with(port, read, None, quick());
    assert_eq!(link.next().await, Status::Starting);
    assert_eq!(link.reason().await, "there is none");
    // One started by hand. Offering Start now would ask a second time.
    let _engine = stand_in(port, "prism-engine").await;
    assert_eq!(link.next().await, Status::Starting);
    link.stays().await;
    answer.send(()).unwrap();
    assert_eq!(link.next().await, Status::Connected);
    assert_eq!(link.did(), (1, 1));
}

#[tokio::test]
async fn an_engine_that_cannot_be_started_says_why() {
    let mut link = link(free_port(), Ok("right"), None);
    assert_eq!(link.next().await, Status::Starting);
    assert_eq!(link.reason().await, "there is none");
    link.stays().await;
    assert_eq!(link.did(), (0, 1));
}

#[test]
fn the_engine_gets_the_apps_directory_and_port() {
    let program = std::env::current_exe().unwrap();
    let command = launch(Some(program.clone()), "/data".into(), 5105)().unwrap();
    assert_eq!(command.get_program(), program);
    let args: Vec<_> = command.get_args().collect();
    assert_eq!(
        args,
        ["--with-app", "--port", "5105", "--data-dir", "/data"]
    );
}

#[test]
fn a_program_given_without_its_folder_is_the_one_here() {
    // The system would look for a bare name in PATH.
    let command = launch(Some("Cargo.toml".into()), "/data".into(), 1)().unwrap();
    let here = std::env::current_dir().unwrap().join("Cargo.toml");
    assert_eq!(command.get_program(), here);
}

#[test]
fn a_missing_program_is_named() {
    let error = launch(Some("/nowhere/engine".into()), "/data".into(), 1)().unwrap_err();
    assert!(error.contains("/nowhere/engine"), "{error}");
    // Without one, it is looked for next to the app.
    let error = launch(None, "/data".into(), 1)().unwrap_err();
    assert!(error.contains("prism-engine"), "{error}");
}
