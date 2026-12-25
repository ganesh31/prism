//! What the app hears as it happens (docs/SPEC.md, Engine API, WebSocket):
//! the hub between the engine and the connections at `/ws`.
//!
//! It has two channels. A connection that falls behind may miss ticks, but
//! nothing else: missing anything on the `account` channel ends it, so the
//! app knows to read everything again. Sending never waits for anyone.

use axum::extract::ws::Utf8Bytes;
use prism_core::{InstrumentKey, Tick};
use prism_feed::FeedBus;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::sync::{broadcast, watch};

const TICKS_HELD: usize = 4096;
const ACCOUNT_HELD: usize = 1024;

/// One message, written once however many connections get it.
#[derive(Debug)]
pub struct Message {
    /// Only for connections subscribed to it; `None` is for all.
    pub key: Option<InstrumentKey>,
    pub text: Utf8Bytes,
}

/// What one connection receives.
pub struct Feeds {
    pub ticks: broadcast::Receiver<Arc<Message>>,
    pub account: broadcast::Receiver<Arc<Message>>,
}

/// The hub. Clones share it.
#[derive(Clone)]
pub struct Live(Arc<Inner>);

struct Inner {
    /// The live ticks' bus, for the last price of a new subscription.
    bus: Arc<FeedBus>,
    ticks: broadcast::Sender<Arc<Message>>,
    account: broadcast::Sender<Arc<Message>>,
    /// How many connections want each symbol.
    wanted: Mutex<HashMap<InstrumentKey, usize>>,
    /// Raised when a symbol gets its first connection or loses its last.
    changed: watch::Sender<()>,
}

fn tick_text(tick: &Tick, replay: bool) -> Utf8Bytes {
    let mut body = json!(tick);
    body["type"] = json!("tick");
    body["replay"] = json!(replay);
    body.to_string().into()
}

impl Live {
    pub fn new(bus: Arc<FeedBus>) -> Self {
        Self(Arc::new(Inner {
            bus,
            ticks: broadcast::channel(TICKS_HELD).0,
            account: broadcast::channel(ACCOUNT_HELD).0,
            wanted: Mutex::default(),
            changed: watch::channel(()).0,
        }))
    }

    pub fn subscribe(&self) -> Feeds {
        Feeds {
            ticks: self.0.ticks.subscribe(),
            account: self.0.account.subscribe(),
        }
    }

    /// How many connections there are.
    pub fn clients(&self) -> usize {
        self.0.account.receiver_count()
    }

    /// A live tick, for the connections subscribed to it.
    pub fn tick(&self, tick: &Tick) {
        if self.clients() == 0 {
            return;
        }
        let key = Some(tick.instrument.clone());
        let text = tick_text(tick, false);
        // No receiver left is not an error.
        let _ = self.0.ticks.send(Arc::new(Message { key, text }));
    }

    /// A message for every connection.
    #[cfg_attr(not(test), expect(dead_code, reason = "Task 3 sends orders"))]
    pub fn account(&self, message: &Value) {
        if self.clients() == 0 {
            return;
        }
        let text = message.to_string().into();
        let _ = self.0.account.send(Arc::new(Message { key: None, text }));
    }

    /// The last price known for `key`, as a tick. The bus keeps no volume.
    pub fn last(&self, key: &InstrumentKey) -> Option<Utf8Bytes> {
        let last = self.0.bus.latest(key)?;
        let tick = Tick {
            instrument: key.clone(),
            ltp: last.price,
            volume: None,
            time: last.time,
        };
        Some(tick_text(&tick, false))
    }

    /// The symbols of a new connection.
    pub fn hold(&self) -> Hold {
        Hold {
            live: self.clone(),
            keys: HashSet::new(),
        }
    }

    /// Every symbol some connection wants.
    pub fn wanted(&self) -> Vec<InstrumentKey> {
        self.counts().keys().cloned().collect()
    }

    /// Raised after [`Self::wanted`] changes.
    pub fn wanted_changes(&self) -> watch::Receiver<()> {
        self.0.changed.subscribe()
    }

    /// Gives up one connection's share of `keys`.
    fn release<'a>(&self, keys: impl IntoIterator<Item = &'a InstrumentKey>) {
        let mut last = false;
        {
            let mut counts = self.counts();
            for key in keys {
                if let Some(count) = counts.get_mut(key) {
                    *count -= 1;
                    if *count == 0 {
                        counts.remove(key);
                        last = true;
                    }
                }
            }
        }
        if last {
            self.0.changed.send_replace(());
        }
    }

    fn counts(&self) -> MutexGuard<'_, HashMap<InstrumentKey, usize>> {
        self.0.wanted.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The symbols one connection wants, until it is dropped.
pub struct Hold {
    live: Live,
    keys: HashSet<InstrumentKey>,
}

impl Hold {
    pub fn has(&self, key: &InstrumentKey) -> bool {
        self.keys.contains(key)
    }

    pub fn keys(&self) -> &HashSet<InstrumentKey> {
        &self.keys
    }

    /// Whether `key` is new here.
    pub fn add(&mut self, key: InstrumentKey) -> bool {
        if !self.keys.insert(key.clone()) {
            return false;
        }
        let first = {
            let mut counts = self.live.counts();
            let count = counts.entry(key).or_default();
            *count += 1;
            *count == 1
        };
        if first {
            self.live.0.changed.send_replace(());
        }
        true
    }

    pub fn remove(&mut self, key: &InstrumentKey) {
        if self.keys.remove(key) {
            self.live.release([key]);
        }
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        self.live.release(&self.keys);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use prism_core::Exchange;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;

    pub fn nse(symbol: &str) -> InstrumentKey {
        InstrumentKey::new(Exchange::Nse, symbol)
    }

    pub fn tick(symbol: &str, ltp: Decimal) -> Tick {
        Tick {
            instrument: nse(symbol),
            ltp,
            volume: Some(1200),
            time: chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap(),
        }
    }

    #[test]
    fn a_symbol_is_wanted_until_its_last_client_leaves() {
        let live = Live::new(Arc::default());
        let mut changes = live.wanted_changes();
        let mut raised = || {
            let raised = changes.has_changed().unwrap();
            changes.mark_unchanged();
            raised
        };
        let (mut a, mut b) = (live.hold(), live.hold());
        assert!(a.add(nse("INFY")));
        assert!(!a.add(nse("INFY")), "once per connection");
        assert!(raised());
        assert!(b.add(nse("INFY")));
        assert!(!raised(), "Nuvama is asked for it already");
        assert_eq!(live.wanted(), [nse("INFY")]);

        drop(a);
        assert!(!raised());
        assert_eq!(live.wanted(), [nse("INFY")]);
        b.remove(&nse("INFY"));
        assert!(raised());
        assert!(live.wanted().is_empty());
        drop(b);
        assert!(!raised());
    }

    #[test]
    fn nothing_is_written_without_clients() {
        let live = Live::new(Arc::default());
        live.tick(&tick("INFY", dec!(1500)));
        live.account(&json!({ "type": "risk" }));
        let mut feeds = live.subscribe();
        assert!(feeds.ticks.try_recv().is_err());
        assert!(feeds.account.try_recv().is_err());
        live.tick(&tick("INFY", dec!(1501)));
        live.account(&json!({ "type": "risk" }));
        assert_eq!(feeds.ticks.try_recv().unwrap().key, Some(nse("INFY")));
        assert_eq!(feeds.account.try_recv().unwrap().key, None);
    }
}
