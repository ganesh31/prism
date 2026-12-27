//! The one connection to prism-engine: finds the engine or starts it, keeps
//! `/ws` open for every widget, and stops the engine it started.
//!
//! It knows nothing of windows. It runs on a thread of its own and reports
//! each change on a channel.

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use prism_core::InstrumentKey;
use prism_secrets::{ExposeSecret as _, KeychainStore, SecretString};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, sleep, timeout, timeout_at};
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::{HeaderValue, StatusCode};
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::{WebSocketStream, client_async};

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

pub enum Command {
    /// Look for the engine again, and start one if nobody answers.
    Start,
    /// Stop the engine if the app started it, then answer.
    Stop(std::sync::mpsc::Sender<()>),
}

/// The symbols the widgets need, and how many need each.
pub type Wanted = HashMap<InstrumentKey, usize>;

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
    mut wanted: watch::Receiver<Wanted>,
    status: mpsc::UnboundedSender<Status>,
) {
    let mut link = Link {
        config,
        status,
        last: None,
        engine: None,
        answered: false,
        hangs: false,
        key: None,
    };
    loop {
        let command = tokio::select! {
            command = commands.recv() => command,
            never = link.work(&mut wanted) => match never {},
        };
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
    status: mpsc::UnboundedSender<Status>,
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
            self.status.send(status).ok();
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
        // Straight to this computer, whatever proxy the system has.
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(self.config.times.answer)
            .build()?;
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
                self.tell(Status::Connected);
                self.stay(socket, wanted).await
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
        let mut have = HashSet::new();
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
                    // Read to answer the engine's pings; no widget uses the
                    // messages yet.
                    message = timeout_at(ask_at, socket.next()) => match message {
                        Ok(Some(Ok(_))) => heard = Instant::now(),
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
