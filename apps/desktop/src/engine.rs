//! The engine as the windows see it: how it stands, and which symbols the
//! widgets need. The connection itself is in `link`.

use std::sync::Arc;
use std::sync::mpsc::channel;
use std::{io, thread};

use gpui_kit::{App, AppContext as _, Context, Entity, Global, Task};
use prism_core::InstrumentKey;
use tokio::sync::{mpsc, watch};

use crate::link::{self, Command, Config, Status, Times, Wanted};

pub struct Engine {
    status: Status,
    commands: mpsc::UnboundedSender<Command>,
    wanted: Arc<watch::Sender<Wanted>>,
    _listening: Task<()>,
}

struct TheEngine(Entity<Engine>);

impl Global for TheEngine {}

/// Finds or starts the engine, on a thread of its own.
pub fn connect(config: Config, cx: &mut App) -> io::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (commands, commands_rx) = mpsc::unbounded_channel();
    let (wanted, wanted_rx) = watch::channel(Wanted::new());
    let (status_tx, status) = mpsc::unbounded_channel();
    thread::Builder::new()
        .name("engine link".into())
        .spawn(move || {
            runtime.block_on(link::run(config, commands_rx, wanted_rx, status_tx));
        })?;
    attach(commands, wanted, status, cx);
    Ok(())
}

/// Makes the app follow a link.
pub(crate) fn attach(
    commands: mpsc::UnboundedSender<Command>,
    wanted: watch::Sender<Wanted>,
    mut status: mpsc::UnboundedReceiver<Status>,
    cx: &mut App,
) {
    let engine = cx.new(|cx: &mut Context<Engine>| Engine {
        status: Status::Starting,
        commands,
        wanted: Arc::new(wanted),
        _listening: cx.spawn(async move |this, cx| {
            while let Some(status) = status.recv().await {
                let told = this.update(cx, |this, cx| {
                    this.status = status;
                    cx.notify();
                });
                if told.is_err() {
                    return;
                }
            }
        }),
    });
    cx.set_global(TheEngine(engine));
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

impl Engine {
    pub fn status(&self) -> &Status {
        &self.status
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
