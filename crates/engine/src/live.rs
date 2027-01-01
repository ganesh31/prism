//! What the app hears as it happens (docs/SPEC.md, Engine API, WebSocket):
//! the hub between the engine and the connections at `/ws`.
//!
//! It has two channels. A connection that falls behind may miss ticks, but
//! nothing else: missing anything on the `account` channel ends it, so the
//! app knows to read everything again. Sending never waits for anyone.

use axum::extract::ws::Utf8Bytes;
use prism_core::{Candle, InstrumentKey, Tick};
use prism_feed::FeedBus;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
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
    /// Its place among the ticks, candles and statuses, which come by two
    /// channels. 0 for a message that has none.
    pub order: u64,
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
    /// The replay being heard. Held while a tick or candle is sent, so no
    /// live one slips in after a replay starts.
    replay: Mutex<Option<Playing>>,
    replays: AtomicU64,
    /// Counts ticks, candles and statuses, while `replay` is held.
    sent: AtomicU64,
}

struct Playing {
    id: u64,
    key: InstrumentKey,
    last: Option<Tick>,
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
            lost: watch::channel(()).0,
            status: watch::channel(None).0,
            openings: Mutex::default(),
            wanted: Mutex::default(),
            changed: watch::channel(()).0,
            replay: Mutex::default(),
            replays: AtomicU64::new(0),
            sent: AtomicU64::new(1),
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

    fn next_order(&self) -> u64 {
        self.0.sent.fetch_add(1, Ordering::Relaxed)
    }

    /// How many connections there are.
    pub fn clients(&self) -> usize {
        self.0.account.receiver_count()
    }

    /// A live tick, for the connections subscribed to it.
    pub fn tick(&self, tick: &Tick) {
        let playing = self.playing();
        let newer = |opening: &Tick| opening.time > tick.time;
        if self.openings().get(&tick.instrument).is_some_and(newer) {
            // The app shows a newer price already.
            return;
        }
        if playing.as_ref().is_none_or(|p| p.key != tick.instrument) {
            self.send_tick(tick, false);
        }
    }

    /// A price asked for, to show until the next live tick. One no newer
    /// than the last live tick is dropped.
    pub fn opening(&self, tick: Tick) {
        // Held, so that a newer live tick is sent after this one.
        let playing = self.playing();
        let newest = self.last_live(&tick.instrument);
        if newest.is_some_and(|last| last.time >= tick.time) {
            return;
        }
        self.openings()
            .insert(tick.instrument.clone(), tick.clone());
        if playing.as_ref().is_none_or(|p| p.key != tick.instrument) {
            self.send_tick(&tick, false);
        }
    }

    fn openings(&self) -> MutexGuard<'_, HashMap<InstrumentKey, Tick>> {
        let openings = self.0.openings.lock();
        openings.unwrap_or_else(PoisonError::into_inner)
    }

    fn send_tick(&self, tick: &Tick, replay: bool) {
        if self.clients() == 0 {
            return;
        }
        let key = Some(tick.instrument.clone());
        let text = tick_text(tick, replay);
        let order = self.next_order();
        // No receiver left is not an error.
        let _ = self.0.ticks.send(Arc::new(Message { key, text, order }));
    }

    fn send_candle(&self, key: &InstrumentKey, candle: &Candle, replay: bool) {
        if self.clients() == 0 {
            return;
        }
        let body = json!({
            "type": "candle",
            "instrument": key,
            "replay": replay,
            "candle": crate::history::row(candle),
        });
        let (key, text) = (Some(key.clone()), body.to_string().into());
        let order = self.next_order();
        let _ = self.0.account.send(Arc::new(Message { key, text, order }));
    }

    /// A message for every connection.
    pub fn account(&self, message: &Value) {
        self.send_account(message, 0);
    }

    fn send_account(&self, message: &Value, order: u64) {
        if self.clients() == 0 {
            return;
        }
        let message = Message {
            key: None,
            text: message.to_string().into(),
            order,
        };
        let _ = self.0.account.send(Arc::new(message));
    }

    /// The engine's status, for every connection and those still to come.
    pub fn status(&self, status: &Value) {
        // Kept before it is sent, so a new connection has one or the other.
        self.0.status.send_replace(Some(status.to_string().into()));
        // In its place: a replayed tick heard after the status that ends the
        // replay would pass for a live one.
        let _playing = self.playing();
        self.send_account(status, self.next_order());
    }

    /// What a new connection hears first.
    pub fn last_status(&self) -> Option<Utf8Bytes> {
        self.0.status.borrow().clone()
    }

    /// The last price known for `key`, as a tick: the replayed one while it
    /// is being replayed.
    pub fn last(&self, key: &InstrumentKey) -> Option<Utf8Bytes> {
        match self.playing().as_ref().filter(|p| p.key == *key) {
            Some(p) => p.last.as_ref().map(|t| tick_text(t, true)),
            None => self.last_live(key).map(|t| tick_text(&t, false)),
        }
    }

    /// For a symbol no longer replayed: with the market closed, no tick
    /// would replace its replayed price.
    fn send_last_live(&self, key: &InstrumentKey) {
        if let Some(tick) = self.last_live(key) {
            self.send_tick(&tick, false);
        }
    }

    /// The newer of the last live tick and the price asked for. The bus
    /// keeps no volume.
    fn last_live(&self, key: &InstrumentKey) -> Option<Tick> {
        let ticked = self.0.bus.latest(key).map(|last| Tick {
            instrument: key.clone(),
            ltp: last.price,
            volume: None,
            time: last.time,
            previous_close: last.previous_close,
        });
        let opening = self.openings().get(key).cloned();
        // The live one if both are of the same time.
        [opening, ticked]
            .into_iter()
            .flatten()
            .max_by_key(|tick| tick.time)
    }

    /// A finished 1m candle built from live ticks.
    pub fn candle(&self, key: &InstrumentKey, candle: &Candle) {
        let playing = self.playing();
        if playing.as_ref().is_none_or(|p| p.key != *key) {
            self.send_candle(key, candle, false);
        }
    }

    fn playing(&self) -> MutexGuard<'_, Option<Playing>> {
        self.0.replay.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether `key` is being replayed.
    pub fn replays(&self, key: &InstrumentKey) -> bool {
        self.playing().as_ref().is_some_and(|p| p.key == *key)
    }

    /// What a new replay of `key` plays. Nobody hears it before it starts.
    pub fn replayed(&self, key: InstrumentKey) -> Replayed {
        Replayed {
            live: self.clone(),
            id: self.0.replays.fetch_add(1, Ordering::Relaxed),
            key,
        }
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

/// One replay's ticks and candles.
pub struct Replayed {
    live: Live,
    id: u64,
    key: InstrumentKey,
}

impl Replayed {
    /// From here on the app hears this replay for its instrument, not the
    /// live feed or an earlier replay.
    pub fn start(&self) {
        let mut playing = self.live.playing();
        let before = playing.replace(Playing {
            id: self.id,
            key: self.key.clone(),
            last: None,
        });
        if let Some(before) = before.filter(|p| p.key != self.key) {
            self.live.send_last_live(&before.key);
        }
    }

    pub fn tick(&self, tick: &Tick) {
        if let Some(p) = self.live.playing().as_mut().filter(|p| p.id == self.id) {
            p.last = Some(tick.clone());
            self.live.send_tick(tick, true);
        }
    }

    pub fn candle(&self, candle: &Candle) {
        if let Some(p) = self.live.playing().as_ref().filter(|p| p.id == self.id) {
            self.live.send_candle(&p.key, candle, true);
        }
    }

    /// The live feed is heard again, from its last price.
    pub fn end(&self) {
        let mut playing = self.live.playing();
        if playing.as_ref().is_some_and(|p| p.id == self.id) {
            *playing = None;
            self.live.send_last_live(&self.key);
        }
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

    /// Every tick waiting, as (symbol, price, replay).
    pub fn ticks(feeds: &mut Feeds) -> Vec<(String, String, bool)> {
        std::iter::from_fn(|| feeds.ticks.try_recv().ok())
            .map(|m| {
                let v: Value = serde_json::from_str(&m.text).unwrap();
                let text = |v: &Value| v.as_str().unwrap().to_owned();
                (
                    text(&v["instrument"]["symbol"]),
                    text(&v["ltp"]),
                    v["replay"].as_bool().unwrap(),
                )
            })
            .collect()
    }

    /// Every message waiting that all or some connections must not miss.
    pub fn account(feeds: &mut Feeds) -> Vec<Value> {
        std::iter::from_fn(|| feeds.account.try_recv().ok())
            .map(|m| serde_json::from_str(&m.text).unwrap())
            .collect()
    }

    pub fn heard(symbol: &str, ltp: &str, replay: bool) -> (String, String, bool) {
        (symbol.into(), ltp.into(), replay)
    }

    #[test]
    fn only_the_last_replay_started_is_heard() {
        let live = Live::new(Arc::default());
        let mut feeds = live.subscribe();
        let (old, new) = (live.replayed(nse("INFY")), live.replayed(nse("INFY")));
        old.start();
        old.tick(&tick("INFY", dec!(1)));
        new.tick(&tick("INFY", dec!(2)));
        new.start();
        old.tick(&tick("INFY", dec!(3)));
        old.end();
        new.tick(&tick("INFY", dec!(4)));
        live.tick(&tick("INFY", dec!(5)));
        assert!(live.replays(&nse("INFY")) && !live.replays(&nse("TCS")));
        new.end();
        assert!(!live.replays(&nse("INFY")));
        live.tick(&tick("INFY", dec!(6)));
        assert_eq!(
            ticks(&mut feeds),
            [
                heard("INFY", "1", true),
                heard("INFY", "4", true),
                heard("INFY", "6", false),
            ]
        );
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
        let sent = ["1", "5", "7"].map(|ltp| heard("INFY", ltp, false));
        assert_eq!(ticks(&mut feeds), sent);
    }

    #[test]
    fn a_price_asked_for_is_not_heard_in_a_replay() {
        let live = Live::new(Arc::default());
        let mut feeds = live.subscribe();
        let replay = live.replayed(nse("INFY"));
        replay.start();
        live.opening(tick("INFY", dec!(1)));
        assert!(ticks(&mut feeds).is_empty());
        replay.end();
        assert_eq!(ticks(&mut feeds), [heard("INFY", "1", false)]);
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
