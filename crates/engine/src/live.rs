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
    /// Raised when a message was lost before it got here.
    pub lost: watch::Receiver<()>,
}

/// The hub. Clones share it.
#[derive(Clone)]
pub struct Live(Arc<Inner>);

struct Inner {
    /// The live ticks' bus, for the last price of a new subscription.
    bus: Arc<FeedBus>,
    ticks: broadcast::Sender<Arc<Message>>,
    account: broadcast::Sender<Arc<Message>>,
    lost: watch::Sender<()>,
    status: watch::Sender<Option<Utf8Bytes>>,
    /// First prices, asked for because the bus had none or an old one.
    /// Apart from the bus: they are for the app to show, nothing else.
    openings: Mutex<HashMap<InstrumentKey, Tick>>,
    /// How many connections want each symbol.
    wanted: Mutex<HashMap<InstrumentKey, usize>>,
    /// Raised when a symbol gets its first connection or loses its last.
    changed: watch::Sender<()>,
}

fn tick_text(tick: &Tick) -> Utf8Bytes {
    let mut body = json!(tick);
    body["type"] = json!("tick");
    body.to_string().into()
}

impl Live {
    pub fn new(bus: Arc<FeedBus>) -> Self {
        Self(Arc::new(Inner {
            bus,
            ticks: broadcast::channel(TICKS_HELD).0,
            account: broadcast::channel(ACCOUNT_HELD).0,
            lost: watch::channel(()).0,
            status: watch::channel(None).0,
            openings: Mutex::default(),
            wanted: Mutex::default(),
            changed: watch::channel(()).0,
        }))
    }

    pub fn subscribe(&self) -> Feeds {
        Feeds {
            ticks: self.0.ticks.subscribe(),
            account: self.0.account.subscribe(),
            lost: self.0.lost.subscribe(),
        }
    }

    /// Ends every connection, as if each had missed a message: the app then
    /// reads everything again.
    pub fn lost(&self) {
        self.0.lost.send_replace(());
    }

    /// How many connections there are.
    pub fn clients(&self) -> usize {
        self.0.account.receiver_count()
    }

    /// A live tick, for the connections subscribed to it.
    pub fn tick(&self, tick: &Tick) {
        let openings = self.openings();
        let newer = |opening: &Tick| opening.time > tick.time;
        // Otherwise the app shows a newer price already.
        if !openings.get(&tick.instrument).is_some_and(newer) {
            self.send_tick(tick);
        }
    }

    /// A price asked for, to show until the next live tick. One no newer
    /// than the last live tick is dropped.
    pub fn opening(&self, tick: Tick) {
        // Held, so that a newer live tick is sent after this one.
        let mut openings = self.openings();
        let newest = self.newest(openings.get(&tick.instrument), &tick.instrument);
        if newest.is_some_and(|last| last.time >= tick.time) {
            return;
        }
        self.send_tick(&tick);
        openings.insert(tick.instrument.clone(), tick);
    }

    fn openings(&self) -> MutexGuard<'_, HashMap<InstrumentKey, Tick>> {
        let openings = self.0.openings.lock();
        openings.unwrap_or_else(PoisonError::into_inner)
    }

    fn send_tick(&self, tick: &Tick) {
        if self.clients() == 0 {
            return;
        }
        let key = Some(tick.instrument.clone());
        let text = tick_text(tick);
        // No receiver left is not an error.
        let _ = self.0.ticks.send(Arc::new(Message { key, text }));
    }

    /// A message for every connection.
    pub fn account(&self, message: &Value) {
        if self.clients() == 0 {
            return;
        }
        let text = message.to_string().into();
        let _ = self.0.account.send(Arc::new(Message { key: None, text }));
    }

    /// The engine's status, for every connection and those still to come.
    pub fn status(&self, status: &Value) {
        // Kept before it is sent, so a new connection has one or the other.
        self.0.status.send_replace(Some(status.to_string().into()));
        self.account(status);
    }

    /// What a new connection hears first.
    pub fn last_status(&self) -> Option<Utf8Bytes> {
        self.0.status.borrow().clone()
    }

    /// The last price known for `key`, as a tick.
    pub fn last(&self, key: &InstrumentKey) -> Option<Utf8Bytes> {
        let last = self.newest(self.openings().get(key), key);
        last.map(|tick| tick_text(&tick))
    }

    /// The newer of the last live tick and `opening`, the price asked for.
    /// The bus keeps no volume.
    fn newest(&self, opening: Option<&Tick>, key: &InstrumentKey) -> Option<Tick> {
        let ticked = self.0.bus.latest(key).map(|last| Tick {
            instrument: key.clone(),
            ltp: last.price,
            volume: None,
            time: last.time,
            previous_close: last.previous_close,
        });
        // The live one if both are of the same time.
        [opening.cloned(), ticked]
            .into_iter()
            .flatten()
            .max_by_key(|tick| tick.time)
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
            previous_close: None,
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

    /// Every tick waiting, as (symbol, price).
    pub fn ticks(feeds: &mut Feeds) -> Vec<(String, String)> {
        std::iter::from_fn(|| feeds.ticks.try_recv().ok())
            .map(|m| {
                let v: Value = serde_json::from_str(&m.text).unwrap();
                let text = |v: &Value| v.as_str().unwrap().to_owned();
                (text(&v["instrument"]["symbol"]), text(&v["ltp"]))
            })
            .collect()
    }

    /// Every message waiting that all or some connections must not miss.
    pub fn account(feeds: &mut Feeds) -> Vec<Value> {
        std::iter::from_fn(|| feeds.account.try_recv().ok())
            .map(|m| serde_json::from_str(&m.text).unwrap())
            .collect()
    }

    #[test]
    fn a_price_asked_for_shows_until_a_newer_live_one() {
        let bus = Arc::new(FeedBus::default());
        let live = Live::new(bus.clone());
        let mut feeds = live.subscribe();
        let at = |ltp, seconds| {
            let mut tick = tick("INFY", ltp);
            tick.time += chrono::Duration::seconds(seconds);
            tick
        };
        let last = || {
            let text = live.last(&nse("INFY")).unwrap();
            let v: Value = serde_json::from_str(&text).unwrap();
            v["ltp"].as_str().unwrap().to_owned()
        };
        live.opening(at(dec!(1), 0));
        assert_eq!(last(), "1", "for a connection that comes later");
        assert!(bus.latest(&nse("INFY")).is_none(), "it can fill no order");

        bus.publish(at(dec!(2), 10));
        live.opening(at(dec!(3), 5));
        live.opening(at(dec!(4), 10));
        assert_eq!(last(), "2");
        // The feed was away from it for a while.
        live.opening(at(dec!(5), 20));
        assert_eq!(last(), "5");
        // One that was on its way meanwhile.
        for late in [at(dec!(6), 15), at(dec!(7), 20)] {
            bus.publish(late.clone());
            live.tick(&late);
        }
        assert_eq!(last(), "7");
        let sent = ["1", "5", "7"].map(|ltp| ("INFY".to_owned(), ltp.to_owned()));
        assert_eq!(ticks(&mut feeds), sent);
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
