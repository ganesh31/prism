//! The one connection to prism-engine: finds the engine or starts it, keeps
//! `/ws` open for every widget, and stops the engine it started.
//!
//! It knows nothing of windows. It runs on a thread of its own and reports
//! each change on a channel. As it alone holds the API key, it also sends the
//! windows' requests.

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use prism_core::{InstrumentKey, Tick};
use prism_secrets::{ExposeSecret as _, KeychainStore, SecretString};
use reqwest::Method;
use serde::Deserialize as _;
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant, sleep, timeout, timeout_at};
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::{HeaderValue, StatusCode};
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::{WebSocketStream, client_async};

use crate::state::EngineState;

#[cfg(test)]
pub(crate) mod tests;

/// How the engine stands, as the bar shows it.
#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Starting,
    Connected,
    Reconnecting,
    /// With the reason.
    NotRunning(String),
}

/// What the link tells the app.
#[derive(Clone, Debug, PartialEq)]
pub enum Report {
    Status(Status),
    /// The engine's own `status`.
    State(EngineState),
    /// The kill switch went on or off. Arrives before the `State` with it.
    KillSwitch {
        halted: bool,
        halts: u64,
    },
    /// A price of a symbol the widgets need.
    Tick {
        tick: Tick,
        /// It is a replay's.
        replay: bool,
    },
    /// All symbols the engine gives no prices for, with its reason's code.
    Refused(Refused),
    /// A status this app can't read, of an engine older or newer than it.
    Unreadable,
}

/// A request to the engine's REST API.
pub struct Ask {
    pub method: Method,
    pub path: String,
    pub body: Option<Value>,
    /// How long the engine may take.
    pub wait: Duration,
    pub answer: oneshot::Sender<Answered>,
}

/// The engine's answer, also when it refuses.
#[derive(PartialEq)]
pub struct Reply {
    pub status: u16,
    pub body: Value,
}

/// Without the body: a login page's address holds the broker's API key.
impl std::fmt::Debug for Reply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut reply = f.debug_struct("Reply");
        reply.field("status", &self.status).finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AskError {
    /// Nothing was sent.
    NotConnected,
    /// It was sent, and may have been done.
    NoAnswer,
}

pub type Answered = Result<Reply, AskError>;

pub enum Command {
    /// Look for the engine again, and start one if nobody answers.
    Start,
    /// Stop the engine if the app started it, then answer.
    Stop(std::sync::mpsc::Sender<()>),
}

/// The symbols the widgets need, and how many need each.
pub type Wanted = HashMap<InstrumentKey, usize>;

/// Symbols the engine refused, and the code it gave.
pub type Refused = HashMap<InstrumentKey, String>;

/// The code when a connection has all the symbols it can.
pub const TOO_MANY: &str = "too_many_symbols";

type Answer<T> = Result<T, String>;

pub struct Config {
    pub port: u16,
    /// Reads the API key; may wait for the user's answer to the keychain.
    pub key: Arc<dyn Fn() -> Answer<SecretString> + Send + Sync>,
    /// The engine's command line, without its stdin and output.
    pub launch: Arc<dyn Fn() -> Answer<std::process::Command> + Send + Sync>,
    /// Where the output of an engine the app starts goes.
    pub log: PathBuf,
    pub times: Times,
}

pub struct Times {
    /// Between two tries.
    pub retry: Duration,
    /// Until a program that took the connection has answered.
    pub answer: Duration,
    /// Until an engine started by hand that went away counts as not running.
    pub gone: Duration,
    /// Without any answer, until a program counts as not answering.
    pub silent: Duration,
    /// Without any message, until the link asks if the engine is there.
    pub quiet: Duration,
    /// For the engine to end its open requests (3 s), handle the last ticks
    /// (2 s) and save its work.
    pub stop: Duration,
}

impl Default for Times {
    fn default() -> Self {
        Self {
            retry: Duration::from_secs(1),
            answer: Duration::from_secs(1),
            gone: Duration::from_secs(10),
            silent: Duration::from_secs(30),
            quiet: Duration::from_secs(10),
            stop: Duration::from_secs(10),
        }
    }
}

/// The key the engine keeps in the keychain. Reads one entry, once.
pub fn key() -> Answer<SecretString> {
    match prism_secrets::read_api_key(&KeychainStore) {
        Ok(Some(key)) => Ok(key),
        Ok(None) => Err("the engine has no key in the keychain".into()),
        Err(e) => Err(e.to_string()),
    }
}

/// Starts `engine`, or the one next to the app, with the app's own data
/// directory and port.
pub fn launch(
    engine: Option<PathBuf>,
    dir: PathBuf,
    port: u16,
) -> impl Fn() -> Answer<std::process::Command> {
    move || {
        let program = match &engine {
            Some(engine) => engine.clone(),
            None => std::env::current_exe()
                .map_err(|e| format!("cannot find the app's own folder: {e}"))?
                .with_file_name(format!("prism-engine{}", std::env::consts::EXE_SUFFIX)),
        };
        if !program.is_file() {
            return Err(format!("there is no {}", program.display()));
        }
        // The system would look for a name without a folder in PATH.
        let program = std::path::absolute(&program)
            .map_err(|e| format!("cannot find {}: {e}", program.display()))?;
        let mut command = std::process::Command::new(program);
        command
            .args(["--with-app", "--port", &port.to_string()])
            .arg("--data-dir")
            .arg(&dir);
        Ok(command)
    }
}

/// Runs until `Command::Stop`, or until the app has dropped its end.
pub async fn run(
    config: Config,
    mut commands: mpsc::UnboundedReceiver<Command>,
    mut asks: mpsc::UnboundedReceiver<Ask>,
    mut wanted: watch::Receiver<Wanted>,
    reports: mpsc::UnboundedSender<Report>,
) {
    let port = config.port;
    let open = watch::Sender::new(None);
    let mut link = Link {
        config,
        reports,
        open: open.clone(),
        last: None,
        engine: None,
        answered: false,
        hangs: false,
        key: None,
    };
    loop {
        let command = {
            let mut work = std::pin::pin!(link.work(&mut wanted));
            loop {
                tokio::select! {
                    biased;
                    command = commands.recv() => break command,
                    // At once, connected or not: one kept for later could
                    // switch brokers when nobody expects it any more.
                    Some(ask) = asks.recv() => {
                        tokio::spawn(answer(port, open.borrow().clone(), ask));
                    }
                    never = &mut work => match never {},
                }
            }
        };
        open.send_replace(None);
        match command {
            // Around again: `work` begins with a fresh look.
            Some(Command::Start) => {
                if link.hangs {
                    link.tell(Status::Starting);
                    link.stop().await;
                }
            }
            Some(Command::Stop(done)) => {
                link.stop().await;
                done.send(()).ok();
                return;
            }
            // Dropping the link closes the engine's stdin.
            None => return,
        }
    }
}

struct Link {
    config: Config,
    reports: mpsc::UnboundedSender<Report>,
    /// The key, while connected.
    open: watch::Sender<Option<SecretString>>,
    /// The status last told.
    last: Option<Status>,
    /// The engine, if the app started it.
    engine: Option<Child>,
    /// That engine has answered before,
    answered: bool,
    /// and no longer does.
    hangs: bool,
    key: Option<SecretString>,
}

/// What answers on the port.
enum Found {
    Engine,
    AnotherProgram,
    /// It takes the connection and says nothing, or breaks it off. An engine
    /// does that while it loads and while it ends.
    Silence,
    Nobody,
}

/// How a try to connect ended.
enum Ended {
    /// Never connected; another try may do.
    NotReached,
    /// Another try would end the same way.
    Refused(String),
    Dropped,
    /// Still open, but the engine has said nothing since.
    Silent(Instant),
}

impl Link {
    fn tell(&mut self, status: Status) {
        if self.last.as_ref() != Some(&status) {
            self.last = Some(status.clone());
            self.reports.send(Report::Status(status)).ok();
        }
    }

    /// Finds or starts the engine and stays connected to it.
    async fn work(&mut self, wanted: &mut watch::Receiver<Wanted>) -> Infallible {
        self.tell(Status::Starting);
        // An engine is started once, and only if none was there before.
        let mut may_start = true;
        // Not running, for a reason already told. One started by hand is
        // still found.
        let mut given_up = false;
        let mut since = Instant::now();
        loop {
            let found = self.look().await;
            if matches!(found, Found::Engine) {
                (self.answered, self.hangs) = (true, false);
                since = Instant::now();
                if self.key.is_none() {
                    // The keychain may ask the user first. Until they answer,
                    // an old reason and a Start button would only bring a
                    // second question.
                    self.tell(Status::Starting);
                    (may_start, given_up) = (false, false);
                }
            }
            match found {
                Found::Engine => match self.connect(wanted).await {
                    Ended::NotReached => {}
                    ended @ (Ended::Dropped | Ended::Silent(_)) => {
                        self.tell(Status::Reconnecting);
                        (may_start, given_up) = (false, false);
                        since = match ended {
                            Ended::Silent(heard) => heard,
                            _ => Instant::now(),
                        };
                    }
                    Ended::Refused(reason) => {
                        // The key may have changed by the next Start. Asking
                        // the keychain before that would only annoy.
                        self.key = None;
                        self.tell(Status::NotRunning(reason));
                        loop {
                            std::future::pending::<()>().await;
                        }
                    }
                },
                Found::AnotherProgram => {
                    given_up = true;
                    self.tell(Status::NotRunning(format!(
                        "port {} is used by another program, or by an older engine",
                        self.config.port
                    )));
                }
                _ if given_up => {}
                found => {
                    let nobody = matches!(found, Found::Nobody);
                    if let Some(reason) = self.absent(nobody, &mut may_start, since) {
                        given_up = true;
                        self.tell(Status::NotRunning(reason));
                    }
                }
            }
            sleep(self.config.times.retry).await;
        }
    }

    /// Nobody answers yet. Starts the engine, or tells why it is not running.
    fn absent(&mut self, nobody: bool, may_start: &mut bool, since: Instant) -> Option<String> {
        if let Some(engine) = &mut self.engine {
            return match engine.try_wait() {
                Ok(None) if self.answered && since.elapsed() >= self.config.times.silent => {
                    self.hangs = true;
                    Some("the engine does not answer".into())
                }
                // However long it takes: the first start downloads a lot.
                Ok(None) => None,
                Ok(Some(status)) => {
                    self.engine = None;
                    let ended = || format!("it ended ({status}); see engine.log");
                    Some(last_error(&self.config.log).unwrap_or_else(ended))
                }
                Err(e) => Some(e.to_string()),
            };
        }
        let times = &self.config.times;
        if nobody && *may_start {
            *may_start = false;
            self.start().err()
        } else if nobody && since.elapsed() >= times.gone {
            Some("it has stopped".into())
        } else if !nobody && since.elapsed() >= times.silent {
            Some(format!(
                "the program on port {} does not answer like an engine",
                self.config.port
            ))
        } else {
            None
        }
    }

    async fn look(&self) -> Found {
        let address = ("127.0.0.1", self.config.port);
        // On its own, because Windows takes 2 s to say that nobody is there.
        match timeout(Duration::from_secs(5), TcpStream::connect(address)).await {
            Ok(Ok(_)) => {}
            Ok(Err(_)) => return Found::Nobody,
            Err(_) => return Found::Silence,
        }
        match self.health().await {
            Ok(body) if body["name"] == "prism-engine" => Found::Engine,
            Ok(_) => Found::AnotherProgram,
            Err(e) if e.is_decode() => Found::AnotherProgram,
            Err(_) => Found::Silence,
        }
    }

    async fn health(&self) -> reqwest::Result<Value> {
        let http = http(self.config.times.answer)?;
        let url = format!("http://127.0.0.1:{}/health", self.config.port);
        http.get(url).send().await?.json().await
    }

    /// Connects and stays until the connection ends.
    async fn connect(&mut self, wanted: &mut watch::Receiver<Wanted>) -> Ended {
        let key = match self.key().await {
            Ok(key) => key,
            Err(reason) => return Ended::Refused(reason),
        };
        let Ok(mut header) = HeaderValue::from_str(key.expose_secret()) else {
            return Ended::Refused("the engine's key in the keychain is damaged".into());
        };
        header.set_sensitive(true);
        let port = self.config.port;
        let mut request = format!("ws://127.0.0.1:{port}/ws")
            .into_client_request()
            .expect("a valid address");
        request.headers_mut().insert("x-api-key", header);
        let opening = async {
            let stream = TcpStream::connect(("127.0.0.1", port)).await?;
            client_async(request, stream).await
        };
        match timeout(self.config.times.answer, opening).await {
            Ok(Ok((socket, _))) => {
                self.open.send_replace(Some(key));
                self.tell(Status::Connected);
                let ended = self.stay(socket, wanted).await;
                self.open.send_replace(None);
                ended
            }
            Ok(Err(tungstenite::Error::Http(answer))) => Ended::Refused(match answer.status() {
                StatusCode::UNAUTHORIZED => "the engine refused the app's key".into(),
                status => format!("the engine refused the connection ({status})"),
            }),
            Ok(Err(_)) | Err(_) => Ended::NotReached,
        }
    }

    /// Reads the key the first time, on a thread that may wait for the user.
    async fn key(&mut self) -> Answer<SecretString> {
        if let Some(key) = &self.key {
            return Ok(key.clone());
        }
        let read = self.config.key.clone();
        let key = tokio::task::spawn_blocking(move || read())
            .await
            .map_err(|e| e.to_string())??;
        self.key = Some(key.clone());
        Ok(key)
    }

    /// Keeps the subscriptions in line with what the widgets need.
    async fn stay(
        &self,
        mut socket: WebSocketStream<TcpStream>,
        wanted: &mut watch::Receiver<Wanted>,
    ) -> Ended {
        let mut heard = Instant::now();
        let mut ask_at = heard + self.config.times.quiet;
        // Asked for, refused ones too.
        let mut have = HashSet::new();
        let mut refused = Refused::new();
        // When the engine's symbol list was downloaded and what it replays, as
        // it said last: with either new, it may take a symbol it refused.
        let mut listed = None;
        loop {
            let need: HashSet<_> = wanted.borrow_and_update().keys().cloned().collect();
            for (action, symbols) in [
                ("unsubscribe", have.difference(&need).collect::<Vec<_>>()),
                ("subscribe", need.difference(&have).collect()),
            ] {
                if symbols.is_empty() {
                    continue;
                }
                let ask = json!({ "action": action, "symbols": symbols }).to_string();
                if socket.send(Message::Text(ask.into())).await.is_err() {
                    return Ended::Dropped;
                }
            }
            have = need;
            loop {
                tokio::select! {
                    Ok(()) = wanted.changed() => break,
                    // Read also to answer the engine's pings.
                    message = timeout_at(ask_at, socket.next()) => match message {
                        Ok(Some(Ok(message))) => {
                            heard = Instant::now();
                            let Message::Text(text) = message else { continue };
                            let message = serde_json::from_str(&text).unwrap_or_default();
                            if note_refused(&message, &mut refused) {
                                self.reports.send(Report::Refused(refused.clone())).ok();
                            }
                            // Answers come in order, so every refusal before
                            // it is known, and now there is room.
                            if message["type"] == "unsubscribe"
                                && refused.values().any(|code| code == TOO_MANY)
                            {
                                have.retain(|key| {
                                    refused.get(key).is_none_or(|code| code != TOO_MANY)
                                });
                                break;
                            }
                            let Some(report) = report(&message) else { continue };
                            let known = match &report {
                                Report::State(state) => {
                                    Some((state.symbols_at.clone(), state.replayed.clone()))
                                }
                                _ => listed.clone(),
                            };
                            self.reports.send(report).ok();
                            if listed != known {
                                listed = known;
                                if refused.is_empty() {
                                    continue;
                                }
                                have.retain(|key| !refused.contains_key(key));
                                break;
                            }
                        }
                        Ok(_) => return Ended::Dropped,
                        Err(_) if heard.elapsed() >= self.config.times.silent => {
                            return Ended::Silent(heard);
                        }
                        // Any working engine answers a ping.
                        Err(_) => {
                            if socket.send(Message::Ping(Default::default())).await.is_err() {
                                return Ended::Dropped;
                            }
                        }
                    },
                }
                ask_at = Instant::now() + self.config.times.quiet;
            }
        }
    }

    fn start(&mut self) -> Answer<()> {
        let mut command = (self.config.launch)()?;
        let log = new_log(&self.config.log).map_err(|e| format!("cannot write its log: {e}"))?;
        let errors = log.try_clone().map_err(|e| e.to_string())?;
        command
            // Its end closes with the app, however the app ends.
            .stdin(Stdio::piped())
            .stdout(log)
            .stderr(errors)
            .env("NO_COLOR", "1");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            // Closing a terminal ends its whole group at once. In a group of
            // its own the engine hears of it from the pipe, and can save.
            command.process_group(0);
        }
        let engine = command
            .spawn()
            .map_err(|e| format!("cannot start it: {e}"))?;
        self.engine = Some(engine);
        (self.answered, self.hangs) = (false, false);
        Ok(())
    }

    /// Lets the engine save its work and end, if the app started it. One that
    /// hangs is killed: left on the port, it would keep every later one out.
    async fn stop(&mut self) {
        let Some(mut engine) = self.engine.take() else {
            return;
        };
        drop(engine.stdin.take());
        let ended = async {
            while let Ok(None) = engine.try_wait() {
                sleep(Duration::from_millis(20)).await;
            }
        };
        if timeout(self.config.times.stop, ended).await.is_err() {
            engine.kill().ok();
            engine.wait().ok();
        }
    }
}

/// Straight to this computer, whatever proxy the system has.
fn http(wait: Duration) -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(wait)
        .build()
}

/// Reads the answer to a subscribe or unsubscribe. Whether `refused` changed.
fn note_refused(message: &Value, refused: &mut Refused) -> bool {
    if !matches!(message["type"].as_str(), Some("subscribe" | "unsubscribe")) {
        return false;
    }
    let before = refused.clone();
    let held = Vec::<InstrumentKey>::deserialize(&message["symbols"]).unwrap_or_default();
    held.iter().for_each(|key| {
        refused.remove(key);
    });
    for row in message["refused"].as_array().into_iter().flatten() {
        if let (Ok(key), Some(code)) = (InstrumentKey::deserialize(row), row["code"].as_str()) {
            refused.insert(key, code.to_owned());
        }
    }
    *refused != before
}

/// What a message says, if the app uses it. No widget uses the others yet.
fn report(message: &Value) -> Option<Report> {
    match (message["type"].as_str()?, message["event"].as_str()) {
        ("status", _) => Some(match EngineState::read(message) {
            Some(state) => Report::State(state),
            None => Report::Unreadable,
        }),
        ("tick", _) => Some(Report::Tick {
            tick: Tick::deserialize(message).ok()?,
            replay: message["replay"].as_bool()?,
        }),
        ("risk", Some("kill_switch")) => {
            match (message["halted"].as_bool(), message["halts"].as_u64()) {
                (Some(halted), Some(halts)) => Some(Report::KillSwitch { halted, halts }),
                _ => None,
            }
        }
        _ => None,
    }
}

async fn answer(port: u16, key: Option<SecretString>, ask: Ask) {
    let answered = match key {
        Some(key) => send(port, &key, &ask).await.map_err(|e| {
            if e.is_connect() {
                AskError::NotConnected
            } else {
                AskError::NoAnswer
            }
        }),
        None => Err(AskError::NotConnected),
    };
    ask.answer.send(answered).ok();
}

async fn send(port: u16, key: &SecretString, ask: &Ask) -> reqwest::Result<Reply> {
    let url = format!("http://127.0.0.1:{port}{}", ask.path);
    let mut header = HeaderValue::from_str(key.expose_secret()).expect("the key /ws took");
    header.set_sensitive(true);
    let mut request = http(ask.wait)?
        .request(ask.method.clone(), url)
        .header("x-api-key", header);
    if let Some(body) = &ask.body {
        request = request.json(body);
    }
    let answer = request.send().await?;
    let status = answer.status().as_u16();
    let body = answer.bytes().await?;
    let body = serde_json::from_slice(&body).unwrap_or_default();
    Ok(Reply { status, body })
}

/// An empty log. The one before it is kept, to look into a crash.
fn new_log(path: &Path) -> io::Result<File> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    if path.exists() {
        fs::rename(path, path.with_extension("old.log"))?;
    }
    File::create(path)
}

/// The reason the engine gave when it could not go on.
fn last_error(log: &Path) -> Option<String> {
    let log = fs::read(log).ok()?;
    let log = String::from_utf8_lossy(&log);
    let error = log.lines().rev().find_map(|l| l.strip_prefix("Error: "));
    error.map(str::to_owned)
}
