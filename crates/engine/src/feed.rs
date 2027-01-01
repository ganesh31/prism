//! Feeds the bus and the app: Nuvama's ticks in, and the symbol set Nuvama is asked for
//! (docs/SPEC.md, Nuvama data and history store, Live ticks).

use crate::live::Live;
use prism_broker::{BrokerError, BrokerResult, ExecutionBroker, MarketData, SessionStatus};
use prism_core::{Exchange, InstrumentKey};
use prism_feed::FeedBus;
use prism_oms::READ_DEADLINE;
use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast::{self, error::RecvError};
use tokio::sync::watch;
use tokio::time::{MissedTickBehavior, interval};

/// How often open orders and positions are read for the symbol set.
const REFRESH: Duration = Duration::from_secs(15);

/// Publishes every tick to the bus. Ends when the source is gone.
pub async fn publish(
    mut ticks: broadcast::Receiver<prism_core::Tick>,
    bus: Arc<FeedBus>,
    live: Live,
) {
    loop {
        match ticks.recv().await {
            Ok(tick) => {
                bus.publish(tick.clone());
                live.tick(&tick);
            }
            Err(RecvError::Lagged(n)) => {
                tracing::warn!(dropped = n, "the feed bus fell behind: dropped old ticks");
            }
            Err(RecvError::Closed) => return,
        }
    }
}

/// The symbols with an open order or position at each broker. A broker that
/// cannot be read keeps the symbols it last had, so a network error does not
/// stop the prices of an open position.
#[derive(Clone, Default)]
struct Held(BTreeMap<&'static str, HashSet<InstrumentKey>>);

impl Held {
    async fn refresh(&mut self, brokers: &[Arc<dyn ExecutionBroker>]) {
        // A broker no longer in use is dropped.
        self.0.retain(|id, _| brokers.iter().any(|b| b.id() == *id));
        for b in brokers {
            // A broker that never answers must not hold up the others.
            let read = tokio::time::timeout(READ_DEADLINE, open_symbols(b.as_ref()));
            let symbols = read.await.unwrap_or_else(|_| {
                let late = format!("no answer within {READ_DEADLINE:?}");
                Err(BrokerError::Network(late))
            });
            match symbols {
                Ok(symbols) => {
                    self.0.insert(b.id(), symbols);
                }
                Err(e) => {
                    tracing::debug!(broker = b.id(), error = %e, "orders and positions not read for the feed");
                }
            }
        }
    }

    /// Everything held, plus `watch`, each once.
    fn with(&self, watch: &[InstrumentKey]) -> Vec<InstrumentKey> {
        let all: HashSet<_> = self.0.values().flatten().chain(watch).cloned().collect();
        all.into_iter().collect()
    }
}

async fn open_symbols(broker: &dyn ExecutionBroker) -> BrokerResult<HashSet<InstrumentKey>> {
    let (orders, positions) = tokio::try_join!(broker.orders(), broker.positions())?;
    let orders = orders
        .into_iter()
        .filter(|o| !o.status.is_final())
        .map(|o| o.request.instrument);
    let positions = positions
        .into_iter()
        .filter(|p| p.net_quantity != 0)
        .map(|p| p.instrument);
    Ok(orders.chain(positions).collect())
}

/// Keeps the subscription to `watch`, what the app asked for, and every symbol
/// with an open order or position at the active broker or paper. A change by
/// the app goes out at once, and everything within a second of a login.
/// `state` is read each time, since the active broker can change; while logged
/// out of Nuvama no broker is read.
pub async fn keep_subscribed(
    data: Arc<dyn MarketData>,
    watch: Vec<InstrumentKey>,
    live: Live,
    state: impl Fn() -> (SessionStatus, Vec<Arc<dyn ExecutionBroker>>),
) {
    let (login, mut logins) = watch::channel(());
    let (read, mut reads) = watch::channel(Held::default());
    let read_brokers = async {
        let mut held = Held::default();
        let mut every = interval(REFRESH);
        every.set_missed_tick_behavior(MissedTickBehavior::Delay);
        every.reset();
        loop {
            tokio::select! {
                _ = every.tick() => {}
                Ok(()) = logins.changed() => every.reset(),
            }
            let (session, brokers) = state();
            if session == SessionStatus::LoggedIn {
                held.refresh(&brokers).await;
                read.send_replace(held.clone());
            }
        }
    };
    // Apart from the reads, so a broker slow to answer holds up no symbol.
    let subscribe = async {
        let mut wanted = live.wanted_changes();
        let mut second = interval(Duration::from_secs(1));
        second.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut was_logged_in = false;
        loop {
            let changed = tokio::select! {
                Ok(()) = reads.changed() => true,
                Ok(()) = wanted.changed() => true,
                _ = second.tick() => false,
            };
            let logged_in = state().0 == SessionStatus::LoggedIn;
            let new_login = logged_in && !was_logged_in;
            was_logged_in = logged_in;
            if new_login {
                login.send_replace(());
            }
            if !(new_login || logged_in && changed) {
                continue;
            }
            let watched = [watch.clone(), live.wanted()].concat();
            let all = reads.borrow().with(&watched);
            if let Err(e) = data.subscribe(&all).await {
                tracing::warn!(error = %e, "could not change the live data symbols");
            }
        }
    };
    tokio::join!(read_brokers, subscribe);
}

/// `active` and `paper`, once each when paper is the active one.
pub fn order_brokers(
    active: Arc<dyn ExecutionBroker>,
    paper: Arc<dyn ExecutionBroker>,
) -> Vec<Arc<dyn ExecutionBroker>> {
    if active.id() == paper.id() {
        vec![paper]
    } else {
        vec![active, paper]
    }
}

/// `NSE:INFY` or `NSE_INDEX:NIFTY`, for `--watch`.
pub fn parse_instrument(text: &str) -> Result<InstrumentKey, String> {
    let (exchange, symbol) = text
        .split_once(':')
        .ok_or("write it as EXCHANGE:SYMBOL, e.g. NSE:INFY")?;
    let exchange: Exchange = serde_json::from_value(exchange.trim().to_uppercase().into())
        .map_err(|_| format!("unknown exchange {exchange:?}"))?;
    let symbol = symbol.trim().to_uppercase();
    if symbol.is_empty() {
        return Err("the symbol is missing".into());
    }
    Ok(InstrumentKey::new(exchange, symbol))
}

/// Appends recorded quote lines to `ticks.jsonl` in `dir`.
pub fn recorder(dir: &Path) -> anyhow::Result<impl FnMut(&str) + Send + 'static> {
    let path = dir.join("ticks.jsonl");
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| anyhow::anyhow!("cannot record ticks to {}: {e}", path.display()))?;
    tracing::info!(path = %path.display(), "recording Nuvama's live quotes");
    let mut failed = false;
    Ok(move |line: &str| {
        if let Err(e) = writeln!(file, "{line}")
            && !std::mem::replace(&mut failed, true)
        {
            tracing::warn!(%e, "could not record a quote");
        }
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use async_trait::async_trait;
    use prism_core::*;
    use rust_decimal_macros::dec;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn nse(symbol: &str) -> InstrumentKey {
        InstrumentKey::new(Exchange::Nse, symbol)
    }

    pub struct Fake {
        id: &'static str,
        /// `None`: cannot be read.
        pub book: Mutex<Option<(Vec<BrokerOrder>, Vec<Position>)>>,
        pub updates: broadcast::Sender<OrderUpdate>,
        /// How long its orders take to arrive once they are read.
        pub slow: Mutex<Duration>,
        /// Reads of its orders, and of its positions.
        pub reads: [AtomicUsize; 2],
        /// Accepts a read and never answers it.
        pub stalled: AtomicBool,
    }

    impl Fake {
        pub fn new(
            id: &'static str,
            orders: Vec<BrokerOrder>,
            positions: Vec<Position>,
        ) -> Arc<Self> {
            Arc::new(Self {
                id,
                book: Mutex::new(Some((orders, positions))),
                updates: broadcast::channel(16).0,
                slow: Mutex::default(),
                reads: Default::default(),
                stalled: AtomicBool::new(false),
            })
        }

        fn read(&self) -> BrokerResult<(Vec<BrokerOrder>, Vec<Position>)> {
            let book = self.book.lock().unwrap().clone();
            book.ok_or(BrokerError::Network("down".into()))
        }
    }

    #[async_trait]
    impl ExecutionBroker for Fake {
        fn id(&self) -> &'static str {
            self.id
        }
        async fn place_order(&self, _: &OrderTag, _: &OrderRequest) -> BrokerResult<BrokerOrderId> {
            unreachable!()
        }
        async fn modify_order(&self, _: &BrokerOrderId, _: &OrderRequest) -> BrokerResult<()> {
            unreachable!()
        }
        async fn cancel_order(&self, _: &BrokerOrderId) -> BrokerResult<()> {
            unreachable!()
        }
        async fn orders(&self) -> BrokerResult<Vec<BrokerOrder>> {
            self.reads[0].fetch_add(1, Ordering::Relaxed);
            if self.stalled.load(Ordering::Relaxed) {
                std::future::pending::<()>().await;
            }
            let (book, slow) = (self.read(), *self.slow.lock().unwrap());
            if !slow.is_zero() {
                tokio::time::sleep(slow).await;
            }
            Ok(book?.0)
        }
        async fn positions(&self) -> BrokerResult<Vec<Position>> {
            self.reads[1].fetch_add(1, Ordering::Relaxed);
            Ok(self.read()?.1)
        }
        fn order_updates(&self) -> broadcast::Receiver<OrderUpdate> {
            self.updates.subscribe()
        }
    }

    pub fn order(symbol: &str, status: OrderStatus) -> BrokerOrder {
        BrokerOrder {
            broker_order_id: BrokerOrderId(symbol.into()),
            tag: None,
            request: OrderRequest {
                instrument: nse(symbol),
                side: Side::Buy,
                quantity: 1,
                order_type: OrderType::Limit,
                product: Product::Mis,
                price: Some(dec!(100)),
                trigger_price: None,
                validity: Validity::Day,
                strategy: None,
            },
            status,
            filled_quantity: 0,
            average_price: None,
            reason: None,
            updated_at: None,
        }
    }

    pub fn position(symbol: &str, net_quantity: i64) -> Position {
        Position {
            instrument: nse(symbol),
            product: Product::Mis,
            net_quantity,
            average_price: dec!(100),
            last_price: None,
            realized_pnl: dec!(0),
        }
    }

    fn sorted(mut keys: Vec<InstrumentKey>) -> Vec<String> {
        keys.sort_by_key(|k| k.to_string());
        keys.iter().map(|k| k.to_string()).collect()
    }

    #[tokio::test]
    async fn the_set_is_open_orders_open_positions_and_the_watch_each_once() {
        let dhan = Fake::new(
            "dhan",
            vec![
                order("INFY", OrderStatus::Open),
                order("DONE", OrderStatus::Complete),
            ],
            vec![position("TCS", -5), position("FLAT", 0)],
        );
        let paper = Fake::new("paper", vec![order("INFY", OrderStatus::Pending)], vec![]);
        let brokers = order_brokers(dhan.clone(), paper.clone());
        let mut held = Held::default();
        held.refresh(&brokers).await;
        let watch = [nse("INFY"), nse("SBIN")];
        assert_eq!(
            sorted(held.with(&watch)),
            ["NSE:INFY", "NSE:SBIN", "NSE:TCS"]
        );

        // A broker that cannot be read keeps its symbols.
        *dhan.book.lock().unwrap() = None;
        held.refresh(&brokers).await;
        assert_eq!(sorted(held.with(&[])), ["NSE:INFY", "NSE:TCS"]);

        // One no longer in use does not.
        held.refresh(&order_brokers(paper.clone(), paper)).await;
        assert_eq!(sorted(held.with(&[])), ["NSE:INFY"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_broker_that_never_answers_holds_nothing_up() {
        let dhan = Fake::new("dhan", vec![order("INFY", OrderStatus::Open)], vec![]);
        let paper = Fake::new("paper", vec![], vec![]);
        let brokers = order_brokers(dhan.clone(), paper.clone());
        let mut held = Held::default();
        held.refresh(&brokers).await;

        dhan.stalled.store(true, Ordering::Relaxed);
        *paper.book.lock().unwrap() = Some((vec![], vec![position("TCS", 5)]));
        held.refresh(&brokers).await;
        // Dhan keeps its last symbols, and paper's new one is in.
        assert_eq!(sorted(held.with(&[])), ["NSE:INFY", "NSE:TCS"]);
    }

    #[tokio::test]
    async fn ticks_reach_the_bus() {
        let bus = Arc::new(FeedBus::default());
        let (tx, rx) = broadcast::channel(4);
        tx.send(Tick {
            instrument: nse("INFY"),
            ltp: dec!(1512.35),
            volume: None,
            time: chrono::Utc::now(),
            previous_close: None,
        })
        .unwrap();
        drop(tx);
        let live = Live::new(bus.clone());
        let mut feeds = live.subscribe();
        publish(rx, bus.clone(), live).await;
        assert!(feeds.ticks.try_recv().is_ok(), "and the app");
        assert_eq!(bus.latest(&nse("INFY")).unwrap().price, dec!(1512.35));
    }

    #[derive(Default)]
    struct Asked(Mutex<Vec<Vec<String>>>);

    #[async_trait]
    impl MarketData for Asked {
        fn id(&self) -> &'static str {
            "asked"
        }
        async fn subscribe(&self, instruments: &[InstrumentKey]) -> BrokerResult<()> {
            // The same set again changes nothing at Nuvama.
            let (mut asked, new) = (self.0.lock().unwrap(), sorted(instruments.to_vec()));
            if asked.last() != Some(&new) {
                asked.push(new);
            }
            Ok(())
        }
        fn ticks(&self) -> broadcast::Receiver<Tick> {
            unreachable!()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_subscription_reaches_the_feed_at_once() {
        let paper = Fake::new("paper", vec![], vec![position("TCS", 5)]);
        let (data, live) = (Arc::new(Asked::default()), Live::new(Arc::default()));
        let brokers = order_brokers(paper.clone(), paper.clone());
        let state = move || (SessionStatus::LoggedIn, brokers.clone());
        let watch = vec![nse("SBIN")];
        tokio::spawn(keep_subscribed(data.clone(), watch, live.clone(), state));
        let soon = || tokio::time::sleep(Duration::from_millis(10));
        soon().await;
        // What it holds is not read again.
        *paper.book.lock().unwrap() = Some((vec![], vec![]));
        let mut app = live.hold();
        app.add(nse("INFY"));
        soon().await;
        drop(app);
        soon().await;
        let held = vec!["NSE:SBIN", "NSE:TCS"];
        let with = vec!["NSE:INFY", "NSE:SBIN", "NSE:TCS"];
        // What needs no broker goes first.
        let first = vec!["NSE:SBIN"];
        assert_eq!(*data.0.lock().unwrap(), [first, held.clone(), with, held]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_broker_does_not_hold_up_a_new_subscription() {
        let paper = Fake::new("paper", vec![], vec![]);
        paper.stalled.store(true, Ordering::Relaxed);
        let (data, live) = (Arc::new(Asked::default()), Live::new(Arc::default()));
        let brokers = order_brokers(paper.clone(), paper);
        let state = move || (SessionStatus::LoggedIn, brokers.clone());
        tokio::spawn(keep_subscribed(data.clone(), vec![], live.clone(), state));
        tokio::time::sleep(Duration::from_millis(10)).await;
        let mut app = live.hold();
        app.add(nse("INFY"));
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(data.0.lock().unwrap().last().unwrap(), &["NSE:INFY"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_login_brings_the_wanted_symbols_within_a_second() {
        let paper = Fake::new("paper", vec![], vec![position("TCS", 5)]);
        let (data, live) = (Arc::new(Asked::default()), Live::new(Arc::default()));
        let brokers = order_brokers(paper.clone(), paper.clone());
        let session = prism_broker::SessionFlag::new(SessionStatus::Expired);
        let now = session.clone();
        let state = move || (now.get(), brokers.clone());
        tokio::spawn(keep_subscribed(data.clone(), vec![], live.clone(), state));
        let mut app = live.hold();
        app.add(nse("INFY"));
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(data.0.lock().unwrap().is_empty());
        assert_eq!(paper.reads[0].load(Ordering::Relaxed), 0);
        for _ in 0..2 {
            session.set(SessionStatus::LoggedIn);
            tokio::time::sleep(Duration::from_millis(1100)).await;
            let last = data.0.lock().unwrap().last().cloned();
            assert_eq!(last.unwrap(), ["NSE:INFY", "NSE:TCS"]);
            session.set(SessionStatus::Expired);
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        assert_eq!(paper.reads[0].load(Ordering::Relaxed), 2, "one a login");
    }

    #[test]
    fn watch_takes_exchange_and_symbol() {
        assert_eq!(parse_instrument("nse:infy").unwrap(), nse("INFY"));
        assert_eq!(
            parse_instrument("NSE_INDEX:NIFTY").unwrap(),
            InstrumentKey::new(Exchange::NseIndex, "NIFTY")
        );
        for bad in ["INFY", "NYSE:IBM", "NSE:"] {
            assert!(parse_instrument(bad).is_err(), "{bad}");
        }
    }
}
