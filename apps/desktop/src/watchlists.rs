//! Every watchlist, as the engine keeps them (docs/SPEC.md, Desktop app and
//! watchlists). All watchlist widgets share this one copy.
//!
//! The engine saves the lists together and only over the revision it was
//! told, so changes go one after the other, each made to the newest lists.

use std::collections::VecDeque;
use std::time::Duration;

use gpui_kit::{App, AppContext as _, Context, Entity, Global, Subscription};
use prism_core::InstrumentKey;
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::engine;
use crate::link::{AskError, Reply};

/// The engine refuses more.
pub const MAX_SYMBOLS: usize = 50;
const PATH: &str = "/api/v1/watchlists";
const WAIT: Duration = Duration::from_secs(5);
/// Between two tries to read the lists.
const RETRY: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct List {
    /// Given by the engine.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    pub name: String,
    pub symbols: Vec<InstrumentKey>,
}

#[derive(Deserialize)]
struct Read {
    revision: u64,
    lists: Vec<List>,
}

/// One change. `list` is a list's id.
#[derive(Clone, Debug)]
pub enum Edit {
    Create {
        name: String,
    },
    Rename {
        list: i64,
        name: String,
    },
    Delete {
        list: i64,
    },
    /// One place up or down.
    Shift {
        list: i64,
        up: bool,
    },
    Add {
        list: i64,
        symbol: InstrumentKey,
    },
    Remove {
        list: i64,
        symbol: InstrumentKey,
    },
    /// Puts a symbol in the place of another, which makes room.
    Place {
        list: i64,
        symbol: InstrumentKey,
        at: InstrumentKey,
    },
}

type Outcome = Result<(), String>;

pub struct Watchlists {
    /// Of the lists below. `None` until they are read on this connection.
    revision: Option<u64>,
    lists: Vec<List>,
    /// They were read at some time.
    known: bool,
    edits: VecDeque<(Edit, oneshot::Sender<Outcome>)>,
    working: bool,
    _engine: Subscription,
}

struct TheWatchlists(Entity<Watchlists>);

impl Global for TheWatchlists {}

pub fn register(cx: &mut App) {
    let lists = cx.new(|cx| Watchlists {
        revision: None,
        lists: Vec::new(),
        known: false,
        edits: VecDeque::new(),
        working: false,
        _engine: cx.observe(&engine::the(cx), |this: &mut Watchlists, _, cx| {
            if engine::of(cx).state().is_none() {
                this.revision = None;
            }
            this.work(cx);
        }),
    });
    cx.set_global(TheWatchlists(lists));
}

pub fn the(cx: &App) -> Entity<Watchlists> {
    cx.global::<TheWatchlists>().0.clone()
}

/// Makes a change. The answer says why if it was not made.
pub fn edit(edit: Edit, cx: &mut App) -> impl Future<Output = Outcome> + use<> {
    let (done, outcome) = oneshot::channel();
    the(cx).update(cx, |this, cx| {
        this.edits.push_back((edit, done));
        this.work(cx);
    });
    async move { outcome.await.unwrap_or_else(|_| Err("Not saved".into())) }
}

fn find(lists: &mut [List], id: i64) -> Result<&mut List, String> {
    let list = lists.iter_mut().find(|list| list.id == Some(id));
    list.ok_or_else(|| "That watchlist is gone".into())
}

impl Edit {
    /// Makes the change here. Whether there was anything to change.
    fn apply(&self, lists: &mut Vec<List>) -> Result<bool, String> {
        match self {
            Self::Create { name } => lists.push(List {
                id: None,
                name: name.clone(),
                symbols: Vec::new(),
            }),
            Self::Rename { list, name } => {
                let list = find(lists, *list)?;
                if list.name == *name {
                    return Ok(false);
                }
                list.name = name.clone();
            }
            Self::Delete { list } => {
                find(lists, *list)?;
                lists.retain(|l| l.id != Some(*list));
            }
            Self::Shift { list, up } => {
                let from = lists.iter().position(|l| l.id == Some(*list));
                let from = from.ok_or("That watchlist is gone")?;
                let to = match up {
                    true => from.checked_sub(1),
                    false => Some(from + 1).filter(|to| *to < lists.len()),
                };
                let Some(to) = to else { return Ok(false) };
                lists.swap(from, to);
            }
            Self::Add { list, symbol } => {
                let list = find(lists, *list)?;
                if list.symbols.contains(symbol) {
                    return Ok(false);
                }
                if list.symbols.len() >= MAX_SYMBOLS {
                    return Err(format!(
                        "{} is full: a watchlist holds {MAX_SYMBOLS} symbols",
                        list.name
                    ));
                }
                list.symbols.push(symbol.clone());
            }
            Self::Remove { list, symbol } => {
                let symbols = &mut find(lists, *list)?.symbols;
                let before = symbols.len();
                symbols.retain(|s| s != symbol);
                return Ok(symbols.len() != before);
            }
            Self::Place { list, symbol, at } => {
                let symbols = &mut find(lists, *list)?.symbols;
                let place = |key| symbols.iter().position(|s| s == key);
                let (Some(from), Some(to)) = (place(symbol), place(at)) else {
                    return Ok(false);
                };
                if from == to {
                    return Ok(false);
                }
                let symbol = symbols.remove(from);
                symbols.insert(to, symbol);
            }
        }
        Ok(true)
    }
}

/// What to do next.
enum Step {
    Read,
    Save(Edit, oneshot::Sender<Outcome>),
    Rest,
}

/// How a save ended.
enum Saved {
    Done(Outcome),
    /// The lists had changed: read them and try again.
    Again,
}

fn why(refused: &Reply) -> String {
    match refused.body["message"].as_str() {
        Some(message) => format!("Not saved: {message}"),
        None => format!("Not saved: the engine answered {}", refused.status),
    }
}

impl Watchlists {
    /// In their order. Empty until they are known.
    pub fn lists(&self) -> &[List] {
        &self.lists
    }

    pub fn known(&self) -> bool {
        self.known
    }

    /// Reads and saves until there is nothing left to do.
    fn work(&mut self, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.working, true) {
            return;
        }
        cx.spawn(async move |this, cx| {
            while let Ok(step) = this.update(cx, |this, cx| {
                let step = this.take(cx);
                if matches!(step, Step::Rest) {
                    this.working = false;
                }
                step
            }) {
                match step {
                    Step::Rest => return,
                    Step::Read => {
                        let Ok(asked) = this.update(cx, |_, cx| {
                            engine::of(cx).ask(Method::GET, PATH, None, WAIT)
                        }) else {
                            return;
                        };
                        let reply = asked.await.ok().filter(|reply| reply.status == 200);
                        let read = reply.is_some_and(|reply| {
                            this.update(cx, |this, cx| this.read(&reply.body, cx))
                                .unwrap_or(false)
                        });
                        if !read {
                            this.update(cx, |this, _| {
                                this.give_up("the engine did not give the watchlists")
                            })
                            .ok();
                            cx.background_executor().timer(RETRY).await;
                        }
                    }
                    Step::Save(edit, done) => {
                        let mut outcome = Err("Not saved: the watchlists keep changing".into());
                        for _ in 0..3 {
                            match Self::save(&this, &edit, cx).await {
                                Saved::Done(done) => {
                                    outcome = done;
                                    break;
                                }
                                Saved::Again => {}
                            }
                        }
                        done.send(outcome).ok();
                    }
                }
            }
        })
        .detach();
    }

    fn take(&mut self, cx: &App) -> Step {
        let Some(state) = engine::of(cx).state() else {
            self.give_up("the engine is not connected");
            return Step::Rest;
        };
        if self.revision.is_none_or(|have| have < state.watchlists) {
            return Step::Read;
        }
        match self.edits.pop_front() {
            Some((edit, done)) => Step::Save(edit, done),
            None => Step::Rest,
        }
    }

    /// Refuses every change that waits: without the lists none can be made.
    fn give_up(&mut self, why: &str) {
        for (_, done) in self.edits.drain(..) {
            done.send(Err(format!("Not saved: {why}"))).ok();
        }
    }

    /// Takes the lists from an answer, if it has them.
    pub(crate) fn read(&mut self, body: &Value, cx: &mut Context<Self>) -> bool {
        let Ok(read) = Read::deserialize(&body["data"]) else {
            return false;
        };
        self.revision = Some(read.revision);
        self.lists = read.lists;
        self.known = true;
        cx.notify();
        true
    }

    async fn save(
        this: &gpui_kit::WeakEntity<Self>,
        edit: &Edit,
        cx: &mut gpui_kit::AsyncApp,
    ) -> Saved {
        let gone = || Saved::Done(Err("Not saved".into()));
        let asked = this.update(cx, |this, cx| {
            let mut lists = this.lists.clone();
            let body = match edit.apply(&mut lists) {
                Ok(true) => json!({ "revision": this.revision, "lists": lists }),
                Ok(false) => return Err(Ok(())),
                Err(why) => return Err(Err(why)),
            };
            Ok(engine::of(cx).ask(Method::PUT, PATH, Some(body), WAIT))
        });
        let answered = match asked {
            Ok(Ok(asked)) => asked.await,
            Ok(Err(outcome)) => return Saved::Done(outcome),
            Err(_) => return gone(),
        };
        let reply = match answered {
            Ok(reply) => reply,
            Err(e) => {
                // It may have been saved.
                this.update(cx, |this, _| this.revision = None).ok();
                return Saved::Done(Err(match e {
                    AskError::NotConnected => "Not saved: the engine is not connected".into(),
                    AskError::NoAnswer => "The engine did not say whether that was saved".into(),
                }));
            }
        };
        if reply.status == 200 {
            let read = this.update(cx, |this, cx| {
                if !this.read(&reply.body, cx) {
                    this.revision = None;
                }
            });
            return read.map_or_else(|_| gone(), |()| Saved::Done(Ok(())));
        }
        if reply.body["code"] != "watchlists_changed" {
            return Saved::Done(Err(why(&reply)));
        }
        let asked = this.update(cx, |_, cx| {
            engine::of(cx).ask(Method::GET, PATH, None, WAIT)
        });
        if let Ok(asked) = asked
            && let Ok(reply) = asked.await
        {
            this.update(cx, |this, cx| this.read(&reply.body, cx)).ok();
        }
        Saved::Again
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prism_core::Exchange;

    fn key(symbol: &str) -> InstrumentKey {
        InstrumentKey::new(Exchange::Nse, symbol)
    }

    fn lists() -> Vec<List> {
        let list = |id, name: &str, symbols: &[&str]| List {
            id: Some(id),
            name: name.into(),
            symbols: symbols.iter().map(|s| key(s)).collect(),
        };
        vec![list(1, "A", &["W", "X", "Y", "Z"]), list(2, "B", &[])]
    }

    fn after(edit: Edit) -> Result<(bool, Vec<List>), String> {
        let mut lists = lists();
        edit.apply(&mut lists).map(|changed| (changed, lists))
    }

    fn placed(symbol: &str, at: &str) -> String {
        let (symbol, at) = (key(symbol), key(at));
        let (_, lists) = after(Edit::Place {
            list: 1,
            symbol,
            at,
        })
        .unwrap();
        lists[0].symbols.iter().map(|s| &*s.symbol).collect()
    }

    #[test]
    fn a_symbol_takes_the_place_it_is_dropped_on() {
        assert_eq!(placed("W", "Y"), "XYWZ");
        assert_eq!(placed("W", "Z"), "XYZW");
        assert_eq!(placed("Z", "W"), "ZWXY");
        assert_eq!(placed("X", "X"), "WXYZ");
        assert_eq!(placed("X", "GONE"), "WXYZ");
    }

    #[test]
    fn lists_shift_within_their_order() {
        let order = |list, up| {
            let (changed, lists) = after(Edit::Shift { list, up }).unwrap();
            (changed, lists[0].id.unwrap())
        };
        assert_eq!(order(2, true), (true, 2));
        assert_eq!(order(1, false), (true, 2));
        assert_eq!(order(1, true), (false, 1));
        assert_eq!(order(2, false), (false, 1));
    }

    #[test]
    fn a_full_list_takes_no_more() {
        let mut lists = lists();
        let add = |symbol: &str| Edit::Add {
            list: 2,
            symbol: key(symbol),
        };
        for i in 0..MAX_SYMBOLS {
            assert_eq!(add(&format!("S{i}")).apply(&mut lists), Ok(true));
        }
        assert_eq!(add("S1").apply(&mut lists), Ok(false), "it is there");
        let why = add("MORE").apply(&mut lists).unwrap_err();
        assert_eq!(why, "B is full: a watchlist holds 50 symbols");
    }

    #[test]
    fn a_list_that_is_gone_is_said() {
        let why = after(Edit::Delete { list: 9 }).unwrap_err();
        assert_eq!(why, "That watchlist is gone");
    }
}
