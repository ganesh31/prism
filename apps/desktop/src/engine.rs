//! The engine as the windows see it: how it stands, what it says, requests
//! to it, and which symbols the widgets need. The connection itself is in `link`.

use std::sync::Arc;
use std::sync::mpsc::channel;
use std::time::Duration;
use std::{io, thread};

use gpui_kit::{App, AppContext as _, Context, Entity, EventEmitter, Global, Task};
use prism_core::InstrumentKey;
use reqwest::Method;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot, watch};

use crate::link::{self, Answered, Ask, AskError, Command, Config, Report, Status, Times, Wanted};
use crate::quotes::{self, Quotes};
use crate::state::{BrokerRow, EngineState, Session};
use crate::watchlists;

pub struct Engine {
    status: Status,
    /// What the engine said last,
    said: Option<EngineState>,
    /// and whether it was said on this connection.
    current: bool,
    /// How many connections there have been.
    connections: u64,
    /// What it said last can't be read.
    unreadable: bool,
    brokers: Vec<BrokerRow>,
    /// The question about the brokers, open or answered on this connection.
    asking: Option<Task<()>>,
    commands: mpsc::UnboundedSender<Command>,
    asks: mpsc::UnboundedSender<Ask>,
    wanted: Arc<watch::Sender<Wanted>>,
    _listening: Task<()>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum EngineEvent {
    /// The kill switch was on when the connection was lost, and is off now.
    KillSwitchLost,
    /// A broker you were logged in to no longer takes the session.
    SessionEnded { id: String },
}

impl EventEmitter<EngineEvent> for Engine {}

struct TheEngine(Entity<Engine>);

impl Global for TheEngine {}

/// Finds or starts the engine, on a thread of its own.
pub fn connect(config: Config, cx: &mut App) -> io::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (commands, commands_rx) = mpsc::unbounded_channel();
    let (wanted, wanted_rx) = watch::channel(Wanted::new());
    let (asks, asks_rx) = mpsc::unbounded_channel();
    let (reports_tx, reports) = mpsc::unbounded_channel();
    thread::Builder::new()
        .name("engine link".into())
        .spawn(move || {
            runtime.block_on(link::run(
                config,
                commands_rx,
                asks_rx,
                wanted_rx,
                reports_tx,
            ));
        })?;
    attach(commands, asks, wanted, reports, cx);
    Ok(())
}

/// Makes the app follow a link.
pub(crate) fn attach(
    commands: mpsc::UnboundedSender<Command>,
    asks: mpsc::UnboundedSender<Ask>,
    wanted: watch::Sender<Wanted>,
    mut reports: mpsc::UnboundedReceiver<Report>,
    cx: &mut App,
) {
    quotes::register(cx);
    let engine = cx.new(|cx: &mut Context<Engine>| Engine {
        status: Status::Starting,
        said: None,
        current: false,
        connections: 0,
        unreadable: false,
        brokers: Vec::new(),
        asking: None,
        commands,
        asks,
        wanted: Arc::new(wanted),
        _listening: cx.spawn(async move |this, cx| {
            // Prices come many at a time, and are drawn once.
            let mut heard = Vec::new();
            while reports.recv_many(&mut heard, 1024).await > 0 {
                let told = this.update(cx, |this, cx| {
                    heard.drain(..).for_each(|report| this.hear(report, cx));
                });
                if told.is_err() {
                    return;
                }
            }
        }),
    });
    cx.set_global(TheEngine(engine));
    watchlists::register(cx);
    cx.on_app_quit(|cx| {
        the(cx).read(cx).stop();
        async {}
    })
    .detach();
}

/// The one engine of the app.
pub fn the(cx: &App) -> Entity<Engine> {
    cx.global::<TheEngine>().0.clone()
}

/// The same, to read it for as long as `cx` lasts.
pub fn of(cx: &App) -> &Engine {
    cx.global::<TheEngine>().0.read(cx)
}

impl Engine {
    pub fn status(&self) -> &Status {
        &self.status
    }

    /// What the engine says now; `None` while that is not known.
    pub fn state(&self) -> Option<&EngineState> {
        self.said.as_ref().filter(|_| self.current)
    }

    /// The number of this connection, while [`Self::state`] is known. One
    /// lost and back at once has another.
    pub fn connection(&self) -> Option<u64> {
        self.state().map(|_| self.connections)
    }

    /// It is connected, but this app can't read what it says of itself.
    pub fn unreadable(&self) -> bool {
        self.unreadable
    }

    /// Every broker, paper included. Empty until the engine has named them.
    pub fn brokers(&self) -> &[BrokerRow] {
        &self.brokers
    }

    /// Sends a request, at once or never.
    pub fn ask(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        wait: Duration,
    ) -> impl Future<Output = Answered> + use<> {
        let (answer, answered) = oneshot::channel();
        let ask = Ask {
            method,
            path: path.into(),
            body,
            wait,
            answer,
        };
        let sent = self.asks.send(ask).is_ok();
        async move {
            match answered.await {
                Ok(answered) => answered,
                Err(_) if sent => Err(AskError::NoAnswer),
                Err(_) => Err(AskError::NotConnected),
            }
        }
    }

    fn hear(&mut self, report: Report, cx: &mut Context<Self>) {
        match report {
            Report::Status(status) => {
                (self.current, self.asking) = (false, None);
                self.unreadable = false;
                self.status = status;
                if self.status == Status::Connected {
                    self.connections += 1;
                    // The engine sends what it has.
                    quotes::the(cx).update(cx, Quotes::clear);
                    self.ask_brokers(cx);
                }
            }
            Report::State(state) => {
                self.compare(&state, cx);
                (self.said, self.current) = (Some(state), true);
                self.unreadable = false;
                if self.asking.is_none() {
                    self.ask_brokers(cx);
                }
            }
            Report::Tick(tick) => {
                return quotes::the(cx).update(cx, |quotes, cx| quotes.set(tick, cx));
            }
            Report::Refused(refused) => {
                return quotes::the(cx).update(cx, |quotes, cx| quotes.set_refused(refused, cx));
            }
            Report::Unreadable => (self.current, self.unreadable) = (false, true),
            Report::KillSwitch { halted, halts } => {
                if let Some(said) = self.said.as_mut().filter(|_| self.current) {
                    (said.halted, said.halts) = (halted, halts);
                }
            }
        }
        cx.notify();
    }

    /// Tells what changed for the worse without you.
    fn compare(&self, now: &EngineState, cx: &mut Context<Self>) {
        let Some(before) = &self.said else { return };
        if before.halted && !now.halted && !self.current {
            cx.emit(EngineEvent::KillSwitchLost);
        }
        for (id, session) in &now.sessions {
            if *session == Session::Expired && before.session(id) == Some(Session::LoggedIn) {
                cx.emit(EngineEvent::SessionEnded { id: id.clone() });
            }
        }
    }

    /// Asks until it knows them, or the connection is lost.
    fn ask_brokers(&mut self, cx: &mut Context<Self>) {
        self.asking = Some(cx.spawn(async move |this, cx| {
            loop {
                let answered = this.update(cx, |this, _| {
                    let wait = Duration::from_secs(5);
                    this.ask(Method::GET, "/api/v1/brokers", None, wait)
                });
                let Ok(answered) = answered else { return };
                let brokers = answered.await.ok();
                if let Some(brokers) = brokers.and_then(|r| BrokerRow::read_all(&r.body)) {
                    this.update(cx, |this, cx| {
                        this.brokers = brokers;
                        cx.notify();
                    })
                    .ok();
                    return;
                }
                cx.background_executor().timer(Duration::from_secs(1)).await;
            }
        }));
    }

    /// Looks for the engine again, and starts one if nobody answers.
    pub fn start(&self) {
        self.commands.send(Command::Start).ok();
    }

    /// Stops the engine if the app started it, and waits while it saves.
    fn stop(&self) {
        let (done, stopped) = channel();
        if self.commands.send(Command::Stop(done)).is_ok() {
            // The link gives up by itself; this is only in case it is stuck.
            let limit = Times::default().stop + Times::default().retry;
            stopped.recv_timeout(limit).ok();
        }
    }
}

/// A symbol a widget needs, for as long as it keeps this.
pub struct Need {
    wanted: Arc<watch::Sender<Wanted>>,
    symbol: InstrumentKey,
}

/// Asks the engine for a symbol. However many widgets need it, the engine is
/// asked once.
pub fn need(symbol: InstrumentKey, cx: &App) -> Need {
    let wanted = the(cx).read(cx).wanted.clone();
    wanted.send_modify(|wanted| *wanted.entry(symbol.clone()).or_default() += 1);
    Need { wanted, symbol }
}

impl Drop for Need {
    fn drop(&mut self) {
        self.wanted.send_modify(|wanted| {
            if let Some(count) = wanted.get_mut(&self.symbol) {
                *count -= 1;
                if *count == 0 {
                    wanted.remove(&self.symbol);
                }
            }
        });
    }
}
