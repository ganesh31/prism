//! The paper broker: a simulated broker whose orders wait for the feed's
//! prices (docs/SPEC.md, Paper broker).
//!
//! Paper is a broker, so its order book is the record for paper orders
//! (docs/adr/0004), and it keeps each order's tag so a retry places nothing
//! twice. [`book`] holds the rules. This module hands it the feed bus's
//! ticks and the time, saves what changed, and only then sends the updates.

mod book;
mod hours;

pub use hours::{DayTimes, PaperHours, paper_day};

use async_trait::async_trait;
use book::{Book, Changed, new_order_id};
use chrono::{DateTime, Utc};
use hours::day_start;
use prism_broker::{
    BrokerError, BrokerPlugin, BrokerResult, Capabilities, ExecutionBroker, SessionStatus,
};
use prism_core::*;
use prism_feed::{FeedBus, GRACE};
use prism_store::{PaperOrder, PaperPosition, PaperStore, StoreResult};
use std::sync::{Arc, Mutex as SyncMutex, PoisonError, Weak};
use std::time::Duration;
use tokio::sync::{Mutex, broadcast, watch};
use tokio::time::MissedTickBehavior;

/// How often the live broker looks at the time, and tries a failed save
/// again.
const CLOCK_TICK: Duration = Duration::from_secs(1);
/// Last prices alone are saved once in this many clock ticks.
const PRICES_EVERY: u32 = 30;
/// How long a shutdown waits for the ticks already published.
const DRAIN: Duration = Duration::from_secs(2);
/// How often a shutdown tries to save, and how long it waits in between.
const LAST_SAVES: u32 = 5;
const SAVE_AGAIN: Duration = Duration::from_millis(200);

/// The time the broker goes by: the wall clock, or one that is set.
struct Clock(Option<SyncMutex<DateTime<Utc>>>);

impl Clock {
    fn at(now: DateTime<Utc>) -> Self {
        Self(Some(SyncMutex::new(now)))
    }

    fn now(&self) -> DateTime<Utc> {
        match &self.0 {
            None => Utc::now(),
            Some(set) => *set.lock().unwrap_or_else(PoisonError::into_inner),
        }
    }

    /// Does nothing to the wall clock.
    fn set(&self, now: DateTime<Utc>) {
        if let Some(set) = &self.0 {
            *set.lock().unwrap_or_else(PoisonError::into_inner) = now;
        }
    }
}

/// The session a replay plays.
#[derive(Debug, Clone, Copy)]
pub struct ReplayDay {
    pub open: DateTime<Utc>,
    pub close: DateTime<Utc>,
    /// How many ticks it has; the session closes after the last.
    pub ticks: u64,
}

/// The book, and what of it is not saved yet.
#[derive(Clone)]
struct State {
    book: Book,
    orders: Vec<PaperOrder>,
    positions: Vec<PaperPosition>,
    /// Sent once the rows are saved.
    updates: Vec<OrderUpdate>,
}

impl State {
    fn new(book: Book) -> Self {
        Self {
            book,
            orders: vec![],
            positions: vec![],
            updates: vec![],
        }
    }

    /// Takes down what a call to the book changed.
    fn note(&mut self, changed: &Changed) {
        for id in &changed.orders {
            let Some(row) = self.book.order(id) else {
                continue;
            };
            let o = &row.order;
            self.updates.push(OrderUpdate {
                broker_order_id: o.broker_order_id.clone(),
                tag: o.tag,
                status: o.status,
                filled_quantity: o.filled_quantity,
                average_price: o.average_price,
                reason: o.reason.clone(),
                time: row.changed,
            });
            let mut waiting = self.orders.iter_mut();
            match waiting.find(|w| w.order.broker_order_id == *id) {
                Some(waiting) => *waiting = row.clone(),
                None => self.orders.push(row.clone()),
            }
        }
        for key in &changed.positions {
            let Some(row) = self.book.position(key) else {
                continue;
            };
            let same = |w: &&mut PaperPosition| {
                w.position.instrument == key.0 && w.position.product == key.1
            };
            match self.positions.iter_mut().find(same) {
                Some(waiting) => *waiting = row.clone(),
                None => self.positions.push(row.clone()),
            }
        }
    }

    fn note_prices(&mut self) {
        let positions = self.book.take_priced();
        self.note(&Changed {
            orders: vec![],
            positions,
        });
    }
}

pub struct PaperBroker {
    id: &'static str,
    me: Weak<Self>,
    /// Numbers the ticks, so an order knows which came after it.
    bus: Arc<FeedBus>,
    clock: Clock,
    /// `None`: nothing outlives the broker.
    store: Option<Arc<dyn PaperStore>>,
    replay: Option<ReplayDay>,
    state: Mutex<State>,
    /// The number of the last tick handled.
    handled: watch::Sender<u64>,
    updates: broadcast::Sender<OrderUpdate>,
}

impl PaperBroker {
    fn build(
        id: &'static str,
        bus: Arc<FeedBus>,
        book: Book,
        clock: Clock,
        store: Option<Arc<dyn PaperStore>>,
        replay: Option<ReplayDay>,
    ) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            id,
            me: me.clone(),
            bus,
            clock,
            store,
            replay,
            state: Mutex::new(State::new(book)),
            handled: watch::Sender::new(0),
            updates: broadcast::channel(1024).0,
        })
    }

    /// Paper on live prices, with its book as it was saved. What fell due
    /// while the engine was off is done first.
    pub async fn open(
        bus: Arc<FeedBus>,
        hours: PaperHours,
        store: Arc<dyn PaperStore>,
    ) -> StoreResult<Arc<Self>> {
        let paper = Self::load(bus, hours, store, Clock(None)).await?;
        paper.start();
        Ok(paper)
    }

    async fn load(
        bus: Arc<FeedBus>,
        hours: PaperHours,
        store: Arc<dyn PaperStore>,
        clock: Clock,
    ) -> StoreResult<Arc<Self>> {
        let now = clock.now();
        let since = day_start(paper_day(now));
        let (orders, positions) = store.load_paper(since).await?;
        let book = Book::new(hours, orders, positions, now);
        let paper = Self::build(PAPER_ID, bus, book, clock, Some(store), None);
        paper.on_clock(false).await;
        Ok(paper)
    }

    /// A replay's own paper broker, going by the replayed time; nothing is
    /// saved. It has another id, so a modify or cancel meant for one of the
    /// two never reaches the other.
    pub fn for_replay(bus: Arc<FeedBus>, hours: PaperHours, day: ReplayDay) -> Arc<Self> {
        let book = Book::new(hours, vec![], vec![], day.open);
        let clock = Clock::at(day.open);
        let paper = Self::build(REPLAY_ID, bus, book, clock, None, Some(day));
        paper.follow_ticks();
        paper
    }

    /// For tests: no tasks and no storage, with the time stopped at `now`.
    pub fn detached(hours: PaperHours, now: DateTime<Utc>) -> Arc<Self> {
        let book = Book::new(hours, vec![], vec![], now);
        Self::build(PAPER_ID, Arc::default(), book, Clock::at(now), None, None)
    }

    /// The tasks below hold the broker weakly: it holds the bus, which would
    /// otherwise keep them, and it, alive.
    fn start(&self) {
        self.follow_ticks();
        let me = self.me.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(CLOCK_TICK);
            every.set_missed_tick_behavior(MissedTickBehavior::Delay);
            for n in 0_u32.. {
                every.tick().await;
                let Some(me) = me.upgrade() else { return };
                me.on_clock(n % PRICES_EVERY == 0).await;
            }
        });
    }

    fn follow_ticks(&self) {
        let mut ticks = self.bus.subscribe("paper broker");
        // Earlier ones never come, so nobody should wait for them.
        self.handled.send_replace(self.bus.published());
        let me = self.me.clone();
        tokio::spawn(async move {
            while let Some((number, tick)) = ticks.recv_numbered().await {
                let Some(me) = me.upgrade() else { return };
                me.on_tick(number, &tick).await;
            }
        });
    }

    async fn on_tick(&self, number: u64, tick: &Tick) {
        let mut state = self.state.lock().await;
        if self.replay.is_some() {
            self.clock.set(tick.time);
        }
        // First, so that a tick after a long sleep is not taken for the last
        // price of a session that ended meanwhile.
        let mut done = vec![state.book.advance(self.clock.now(), number)];
        done.push(state.book.on_tick(number, tick));
        if let Some(day) = self.replay.filter(|day| number >= day.ticks) {
            self.clock.set(day.close);
            done.push(state.book.advance(day.close + GRACE, number));
        }
        for changed in &done {
            state.note(changed);
        }
        if done.iter().any(|c| *c != Changed::default()) {
            self.save(&mut state).await;
        }
        drop(state);
        self.handled.send_replace(number);
    }

    async fn on_clock(&self, prices: bool) {
        let mut state = self.state.lock().await;
        let after = self.bus.published();
        let changed = state.book.advance(self.clock.now(), after);
        state.note(&changed);
        if prices {
            state.note_prices();
        }
        self.save(&mut state).await;
    }

    /// Returns once every tick up to `number` has been handled.
    pub async fn caught_up(&self, number: u64) {
        let mut handled = self.handled.subscribe();
        // The sender is `self`'s, so it cannot be gone.
        let _ = handled.wait_for(|n| *n >= number).await;
    }

    /// Handles the ticks published so far, then saves everything. `false` if
    /// either did not work: what is missing is lost once the engine stops.
    #[must_use]
    pub async fn shut_down(&self) -> bool {
        let ticks = self.caught_up(self.bus.published());
        let handled = tokio::time::timeout(DRAIN, ticks).await.is_ok();
        if !handled {
            tracing::error!("the last ticks were not handled in time");
        }
        let mut saved = self.flush().await;
        for _ in 1..LAST_SAVES {
            if saved {
                break;
            }
            tokio::time::sleep(SAVE_AGAIN).await;
            saved = self.flush().await;
        }
        handled && saved
    }

    /// Saves what is not saved yet, last prices included. Whether it could.
    async fn flush(&self) -> bool {
        let mut state = self.state.lock().await;
        state.note_prices();
        self.save(&mut state).await
    }

    /// Saves what waits, then sends its updates. After a failure all of it
    /// goes on waiting for the next try.
    async fn save(&self, state: &mut State) -> bool {
        if let Some(store) = &self.store
            && !(state.orders.is_empty() && state.positions.is_empty())
        {
            let (orders, positions) = (state.orders.clone(), state.positions.clone());
            if let Err(e) = store.save_paper(orders, positions).await {
                tracing::error!(error = %e, "paper orders could not be saved");
                return false;
            }
        }
        state.orders.clear();
        state.positions.clear();
        for update in state.updates.drain(..) {
            // No receiver yet is fine: the order book has it.
            let _ = self.updates.send(update);
        }
        true
    }

    /// Runs a request on a copy of the book, which takes its place once it
    /// is saved. What is due by now is done first, and stands even if the
    /// request is refused. In a task of its own, so a caller that goes away midway
    /// cannot leave the store and the book apart.
    async fn change<T: Send + 'static>(
        &self,
        change: impl FnOnce(&mut Book, DateTime<Utc>, u64) -> BrokerResult<(T, Changed)>
        + Send
        + 'static,
    ) -> BrokerResult<T> {
        let me = self.me.upgrade().expect("it is borrowed, so it is alive");
        let task = tokio::spawn(async move {
            let mut state = me.state.lock().await;
            let (now, after) = (me.clock.now(), me.bus.published());
            let due = state.book.advance(now, after);
            if due != Changed::default() {
                state.note(&due);
                // What can't be saved now goes on waiting, as on the clock.
                me.save(&mut state).await;
            }
            let mut next = state.clone();
            let (out, changed) = change(&mut next.book, now, after)?;
            next.note(&changed);
            if !me.save(&mut next).await {
                return Err(BrokerError::Rejected("could not save the order".into()));
            }
            *state = next;
            Ok(out)
        });
        task.await
            .unwrap_or_else(|e| Err(BrokerError::Rejected(format!("paper broker failed: {e}"))))
    }

    async fn saved_tag(&self, tag: &OrderTag) -> BrokerResult<Option<BrokerOrderId>> {
        let Some(store) = &self.store else {
            return Ok(None);
        };
        store.paper_order_by_tag(tag).await.map_err(|e| {
            tracing::error!(error = %e, "saved paper orders could not be read");
            BrokerError::Rejected("could not read the saved orders".into())
        })
    }
}

#[async_trait]
impl ExecutionBroker for PaperBroker {
    fn id(&self) -> &'static str {
        self.id
    }

    async fn place_order(&self, tag: &OrderTag, req: &OrderRequest) -> BrokerResult<BrokerOrderId> {
        // An order from an earlier day is in the store only, and nothing
        // adds one there behind this check.
        if let Some(id) = self.saved_tag(tag).await? {
            return Ok(id);
        }
        let (tag, req) = (*tag, req.clone());
        self.change(move |book, now, after| {
            if let Some(id) = book.by_tag(&tag) {
                return Ok((id.clone(), Changed::default()));
            }
            let id = new_order_id();
            let changed = book.place(id.clone(), Some(tag), &req, now, after)?;
            Ok((id, changed))
        })
        .await
    }

    async fn find_tag(&self, tag: &OrderTag) -> BrokerResult<Option<BrokerOrderId>> {
        let held = self.state.lock().await.book.by_tag(tag).cloned();
        match held {
            Some(id) => Ok(Some(id)),
            None => self.saved_tag(tag).await,
        }
    }

    async fn modify_order(&self, id: &BrokerOrderId, updated: &OrderRequest) -> BrokerResult<()> {
        let (id, updated) = (id.clone(), updated.clone());
        self.change(move |book, now, after| Ok(((), book.modify(&id, &updated, now, after)?)))
            .await
    }

    async fn cancel_order(&self, id: &BrokerOrderId) -> BrokerResult<()> {
        let id = id.clone();
        self.change(move |book, now, _| Ok(((), book.cancel(&id, now)?)))
            .await
    }

    async fn orders(&self) -> BrokerResult<Vec<BrokerOrder>> {
        let state = self.state.lock().await;
        Ok(state.book.orders(paper_day(self.clock.now())))
    }

    async fn positions(&self) -> BrokerResult<Vec<Position>> {
        let state = self.state.lock().await;
        Ok(state.book.positions(paper_day(self.clock.now())))
    }

    fn order_updates(&self) -> broadcast::Receiver<OrderUpdate> {
        self.updates.subscribe()
    }
}

pub const PAPER_ID: &str = "paper";
/// The paper broker of a running replay.
pub const REPLAY_ID: &str = "replay";

/// The paper broker as a plugin, for paper mode. Always logged in.
pub struct PaperPlugin {
    broker: Arc<PaperBroker>,
}

impl PaperPlugin {
    pub fn new(broker: Arc<PaperBroker>) -> Self {
        Self { broker }
    }
}

impl BrokerPlugin for PaperPlugin {
    fn id(&self) -> &'static str {
        PAPER_ID
    }
    fn display_name(&self) -> &'static str {
        "Paper"
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            orders: true,
            sandbox: true,
            order_updates: true,
            ..Capabilities::default()
        }
    }
    fn session_status(&self) -> SessionStatus {
        SessionStatus::LoggedIn
    }
    fn execution(&self) -> Option<Arc<dyn ExecutionBroker>> {
        Some(self.broker.clone())
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    /// Paper on Thursday 24 December 2026 at 11:00 IST, with no feed.
    pub fn paper() -> Arc<PaperBroker> {
        PaperBroker::detached(hours::tests::hours(), hours::tests::dec(24, 11, 0, 0))
    }
}

#[cfg(test)]
mod tests {
    use super::hours::tests::{dec as at, hours, infy};
    use super::*;
    use prism_store::{Store, StoreError};
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    fn t(h: u32, m: u32, s: u32) -> DateTime<Utc> {
        at(24, h, m, s)
    }

    fn buy(quantity: u32, price: Decimal) -> OrderRequest {
        OrderRequest {
            instrument: infy(),
            side: Side::Buy,
            quantity,
            order_type: OrderType::Limit,
            product: Product::Mis,
            price: Some(price),
            trigger_price: None,
            validity: Validity::Day,
            strategy: None,
        }
    }

    fn tick(ltp: Decimal, time: DateTime<Utc>) -> Tick {
        Tick {
            instrument: infy(),
            ltp,
            volume: None,
            time,
            previous_close: None,
        }
    }

    /// Hands the broker its bus's next tick, as its task would.
    async fn trade(paper: &PaperBroker, ltp: Decimal, time: DateTime<Utc>) {
        let tick = tick(ltp, time);
        paper.bus.publish(tick.clone());
        paper.on_tick(paper.bus.published(), &tick).await;
    }

    async fn saved_in(store: Arc<dyn PaperStore>, now: DateTime<Utc>) -> Arc<PaperBroker> {
        let clock = Clock::at(now);
        PaperBroker::load(Arc::default(), hours(), store, clock)
            .await
            .unwrap()
    }

    /// A store that can fail or dawdle.
    struct Flaky {
        store: Store,
        failures: AtomicUsize,
        slow: Duration,
    }

    impl Flaky {
        fn new(failures: usize, slow: Duration) -> Arc<Self> {
            Arc::new(Self {
                store: Store::open_in_memory().unwrap(),
                failures: AtomicUsize::new(failures),
                slow,
            })
        }
    }

    #[async_trait]
    impl PaperStore for Flaky {
        async fn load_paper(
            &self,
            since: DateTime<Utc>,
        ) -> StoreResult<(Vec<PaperOrder>, Vec<PaperPosition>)> {
            self.store.load_paper(since).await
        }
        async fn save_paper(
            &self,
            orders: Vec<PaperOrder>,
            positions: Vec<PaperPosition>,
        ) -> StoreResult<()> {
            if self.failures.load(Ordering::SeqCst) > 0 {
                self.failures.fetch_sub(1, Ordering::SeqCst);
                return Err(StoreError::Task("disk full".into()));
            }
            self.store.save_paper(orders, positions).await?;
            tokio::time::sleep(self.slow).await;
            Ok(())
        }
        async fn paper_order_by_tag(&self, tag: &OrderTag) -> StoreResult<Option<BrokerOrderId>> {
            self.store.paper_order_by_tag(tag).await
        }
    }

    #[tokio::test]
    async fn a_restart_keeps_orders_positions_and_tags() {
        let store = Arc::new(Store::open_in_memory().unwrap());
        let paper = saved_in(store.clone(), t(10, 0, 0)).await;
        let (bought, stop) = (OrderTag::new(), OrderTag::new());
        let mut cnc = buy(75, dec!(101));
        cnc.product = Product::Cnc;
        let first = paper.place_order(&bought, &cnc).await.unwrap();
        trade(&paper, dec!(100), t(10, 0, 1)).await;
        let sl = OrderRequest {
            order_type: OrderType::StopLoss,
            trigger_price: Some(dec!(102)),
            ..buy(5, dec!(103))
        };
        let second = paper.place_order(&stop, &sl).await.unwrap();
        trade(&paper, dec!(104), t(10, 0, 2)).await;
        assert!(paper.flush().await);

        let again = saved_in(store.clone(), t(10, 5, 0)).await;
        assert_eq!(again.orders().await.unwrap(), paper.orders().await.unwrap());
        let positions = again.positions().await.unwrap();
        assert_eq!(positions, paper.positions().await.unwrap());
        assert_eq!(positions[0].net_quantity, 75);
        let key = (infy(), Product::Cnc);
        let last = again.state.lock().await.book.position(&key).cloned();
        assert_eq!(last.unwrap().position.last_price, Some(dec!(104)));
        // Already triggered: the limit alone decides now.
        trade(&again, dec!(101), t(10, 5, 1)).await;
        let orders = again.orders().await.unwrap();
        assert_eq!(orders[1].average_price, Some(dec!(103)));
        assert_eq!(again.place_order(&stop, &sl).await.unwrap(), second);

        // Days later the book is empty and the tags are still known.
        let later = saved_in(store, at(28, 10, 0, 0)).await;
        assert_eq!(later.find_tag(&bought).await.unwrap(), Some(first.clone()));
        assert_eq!(later.place_order(&bought, &cnc).await.unwrap(), first);
        assert_eq!(later.find_tag(&OrderTag::new()).await.unwrap(), None);
        let shown = later.orders().await.unwrap();
        assert!(shown.iter().all(|o| o.tag.is_none()), "{shown:?}");
    }

    #[tokio::test]
    async fn a_price_crossed_while_the_engine_was_off_fills_nothing() {
        let store = Arc::new(Store::open_in_memory().unwrap());
        let paper = saved_in(store.clone(), t(10, 0, 0)).await;
        let req = buy(5, dec!(100));
        paper.place_order(&OrderTag::new(), &req).await.unwrap();

        // Back at 13:00, and told of the last trade, at 11:30.
        let again = saved_in(store, t(13, 0, 0)).await;
        trade(&again, dec!(95), t(11, 30, 0)).await;
        let shown = again.orders().await.unwrap();
        assert_eq!(shown[0].status, OrderStatus::Open);
        trade(&again, dec!(95), t(13, 0, 1)).await;
        let shown = again.orders().await.unwrap();
        assert_eq!(shown[0].status, OrderStatus::Complete);
    }

    #[tokio::test]
    async fn flush_saves_last_prices() {
        let store = Arc::new(Store::open_in_memory().unwrap());
        let paper = saved_in(store.clone(), t(10, 0, 0)).await;
        let req = buy(5, dec!(100));
        paper.place_order(&OrderTag::new(), &req).await.unwrap();
        trade(&paper, dec!(99), t(10, 0, 1)).await;
        trade(&paper, dec!(97), t(10, 0, 2)).await;
        let last = async || {
            let (_, positions) = store.load_paper(t(9, 0, 0)).await.unwrap();
            positions[0].position.last_price
        };
        // A price alone is not worth a write per tick.
        assert_eq!(last().await, Some(dec!(99)));
        assert!(paper.flush().await);
        assert_eq!(last().await, Some(dec!(97)));
    }

    #[tokio::test]
    async fn a_shutdown_handles_and_saves_the_last_tick() {
        let bus = Arc::new(FeedBus::default());
        let store = Arc::new(Store::open_in_memory().unwrap());
        let clock = Clock::at(t(10, 0, 0));
        let paper = PaperBroker::load(bus.clone(), hours(), store.clone(), clock);
        let paper = paper.await.unwrap();
        paper.follow_ticks();
        let req = buy(5, dec!(100));
        paper.place_order(&OrderTag::new(), &req).await.unwrap();
        // Published, and not handled yet.
        bus.publish(tick(dec!(99), t(10, 0, 1)));
        assert!(paper.shut_down().await);
        let (orders, positions) = store.load_paper(t(9, 0, 0)).await.unwrap();
        assert_eq!(orders[0].order.status, OrderStatus::Complete);
        assert_eq!(positions[0].position.last_price, Some(dec!(99)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_shutdown_says_if_ticks_were_left_unhandled() {
        let paper = PaperBroker::detached(hours(), t(10, 0, 0));
        assert!(paper.shut_down().await);
        // No task handles it.
        paper.bus.publish(tick(dec!(99), t(10, 0, 1)));
        assert!(!paper.shut_down().await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_shutdown_waits_for_no_tick_from_before_paper_began() {
        let bus = Arc::new(FeedBus::default());
        bus.publish(tick(dec!(99), t(9, 59, 0)));
        let day = ReplayDay {
            open: t(9, 15, 0),
            close: t(15, 30, 0),
            ticks: 100,
        };
        let paper = PaperBroker::for_replay(bus, hours(), day);
        assert!(paper.shut_down().await);
    }

    #[tokio::test]
    async fn a_shutdown_tries_to_save_again_and_says_if_it_could_not() {
        for (failures, saves) in [(2, true), (100, false)] {
            let store = Flaky::new(0, Duration::ZERO);
            let paper = saved_in(store.clone(), t(10, 0, 0)).await;
            let req = buy(5, dec!(100));
            paper.place_order(&OrderTag::new(), &req).await.unwrap();
            store.failures.store(failures, Ordering::SeqCst);
            trade(&paper, dec!(99), t(10, 0, 1)).await;
            assert_eq!(paper.shut_down().await, saves);
            let (orders, _) = store.load_paper(t(9, 0, 0)).await.unwrap();
            assert_eq!(orders[0].order.status == OrderStatus::Complete, saves);
        }
    }

    #[tokio::test]
    async fn a_request_meets_the_book_after_what_was_due() {
        let paper = PaperBroker::detached(hours(), t(15, 0, 0));
        let market = |side, quantity| OrderRequest {
            order_type: OrderType::Market,
            price: None,
            side,
            ..buy(quantity, dec!(0))
        };
        let bought = market(Side::Buy, 10);
        paper.place_order(&OrderTag::new(), &bought).await.unwrap();
        trade(&paper, dec!(100), t(15, 0, 1)).await;
        // Square-off is due, and the clock has not looked yet: the order
        // that closes all ten comes first.
        paper.clock.set(t(15, 15, 0));
        let sold = market(Side::Sell, 5);
        let refused = paper.place_order(&OrderTag::new(), &sold).await;
        assert!(matches!(refused, Err(BrokerError::Rejected(_))));
        // Refused, and what was due stands.
        let own = paper.orders().await.unwrap().split_off(1);
        assert_eq!((own.len(), own[0].request.quantity), (1, 10));
        trade(&paper, dec!(101), t(15, 15, 1)).await;
        let sells: Vec<_> = paper.orders().await.unwrap().split_off(1);
        assert_eq!((sells.len(), sells[0].filled_quantity), (1, 10));
    }

    #[tokio::test]
    async fn an_update_goes_out_only_once_its_row_is_saved() {
        let store = Flaky::new(0, Duration::ZERO);
        let paper = saved_in(store.clone(), t(10, 0, 0)).await;
        let (tag, req) = (OrderTag::new(), buy(5, dec!(100)));
        let id = paper.place_order(&tag, &req).await.unwrap();
        let mut updates = paper.order_updates();
        store.failures.store(1, Ordering::SeqCst);
        trade(&paper, dec!(99), t(10, 0, 1)).await;
        let shown = paper.orders().await.unwrap();
        assert_eq!(shown[0].status, OrderStatus::Complete);
        assert!(updates.try_recv().is_err());

        paper.on_clock(false).await;
        let update = updates.try_recv().unwrap();
        assert_eq!(update.broker_order_id, id);
        assert_eq!(update.status, OrderStatus::Complete);
        assert_eq!(update.average_price, Some(dec!(100)));
        assert!(updates.try_recv().is_err());
        let (orders, positions) = store.load_paper(t(9, 0, 0)).await.unwrap();
        assert_eq!(orders[0].order.status, OrderStatus::Complete);
        assert_eq!(positions[0].position.net_quantity, 5);
    }

    #[tokio::test]
    async fn an_order_that_cannot_be_saved_is_not_placed() {
        let store = Flaky::new(1, Duration::ZERO);
        let paper = saved_in(store, t(10, 0, 0)).await;
        let tag = OrderTag::new();
        let refused = paper.place_order(&tag, &buy(5, dec!(100))).await;
        assert!(matches!(refused, Err(BrokerError::Rejected(_))));
        assert_eq!(paper.orders().await.unwrap(), []);
        assert!(paper.place_order(&tag, &buy(5, dec!(100))).await.is_ok());
        assert_eq!(paper.orders().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_request_dropped_midway_leaves_one_book() {
        let store = Flaky::new(0, Duration::from_millis(50));
        let paper = saved_in(store.clone(), t(10, 0, 0)).await;
        let (tag, req) = (OrderTag::new(), buy(5, dec!(100)));
        // The app hangs up while the order is being saved.
        let place = paper.place_order(&tag, &req);
        let hung_up = tokio::time::timeout(Duration::from_millis(10), place).await;
        assert!(hung_up.is_err());
        let shown = paper.orders().await.unwrap();
        let (saved, _) = store.load_paper(t(9, 0, 0)).await.unwrap();
        assert_eq!((shown.len(), saved.len()), (1, 1));
    }

    #[tokio::test]
    async fn placing_and_cancelling_send_updates() {
        let paper = PaperBroker::detached(hours(), t(10, 0, 0));
        let mut updates = paper.order_updates();
        let tag = OrderTag::new();
        let id = paper.place_order(&tag, &buy(5, dec!(100))).await.unwrap();
        paper.modify_order(&id, &buy(6, dec!(100))).await.unwrap();
        paper.cancel_order(&id).await.unwrap();
        for status in [OrderStatus::Open, OrderStatus::Open, OrderStatus::Cancelled] {
            let u = updates.try_recv().unwrap();
            assert_eq!((u.status, u.tag), (status, Some(tag)));
        }
        assert_eq!(paper.orders().await.unwrap()[0].request.quantity, 6);
    }

    #[tokio::test]
    async fn concurrent_places_with_one_tag_make_one_order() {
        let paper = PaperBroker::detached(hours(), t(10, 0, 0));
        let (tag, req) = (OrderTag::new(), buy(5, dec!(100)));
        let (a, b) = tokio::join!(paper.place_order(&tag, &req), paper.place_order(&tag, &req));
        assert_eq!(a.unwrap(), b.unwrap());
        assert_eq!(paper.orders().await.unwrap().len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_fill_and_a_cancel_at_once_leave_one_outcome() {
        for _ in 0..50 {
            let paper = PaperBroker::detached(hours(), t(10, 0, 0));
            let req = buy(5, dec!(100));
            let id = paper.place_order(&OrderTag::new(), &req).await.unwrap();
            let other = paper.clone();
            let fill = tokio::spawn(async move { trade(&other, dec!(99), t(10, 0, 1)).await });
            let cancelled = paper.cancel_order(&id).await.is_ok();
            fill.await.unwrap();
            let filled = paper.orders().await.unwrap()[0].status == OrderStatus::Complete;
            let held = !paper.positions().await.unwrap().is_empty();
            assert_eq!((filled, held), (!cancelled, !cancelled));
        }
    }

    #[tokio::test]
    async fn the_first_tick_after_a_sleep_closes_nothing_at_its_price() {
        let paper = PaperBroker::detached(hours(), t(15, 0, 0));
        let req = OrderRequest {
            order_type: OrderType::Market,
            price: None,
            ..buy(10, dec!(0))
        };
        paper.place_order(&OrderTag::new(), &req).await.unwrap();
        trade(&paper, dec!(100), t(15, 0, 1)).await;
        paper.clock.set(t(15, 15, 0));
        paper.on_clock(false).await;
        // The laptop sleeps until Monday.
        paper.clock.set(at(28, 9, 20, 0));
        trade(&paper, dec!(150), at(28, 9, 20, 0)).await;
        let own = paper.orders().await.unwrap();
        assert_eq!(own[0].average_price, Some(dec!(100)));
        assert_eq!(paper.positions().await.unwrap(), []);
    }

    #[tokio::test]
    async fn the_live_tasks_follow_the_bus() {
        let bus = Arc::new(FeedBus::default());
        let store = Arc::new(Store::open_in_memory().unwrap());
        let clock = Clock::at(t(10, 0, 0));
        let paper = PaperBroker::load(bus.clone(), hours(), store, clock);
        let paper = paper.await.unwrap();
        paper.start();
        let req = buy(5, dec!(100));
        paper.place_order(&OrderTag::new(), &req).await.unwrap();
        bus.publish(tick(dec!(99), t(10, 0, 1)));
        paper.caught_up(bus.published()).await;
        let shown = paper.orders().await.unwrap();
        assert_eq!(shown[0].status, OrderStatus::Complete);
    }

    #[test]
    fn plugin_offers_orders_only_and_is_logged_in() {
        let plugin = PaperPlugin::new(PaperBroker::detached(hours(), t(10, 0, 0)));
        let caps = plugin.capabilities();
        assert!(caps.orders && !caps.live_data && !caps.history);
        assert_eq!(plugin.session_status(), SessionStatus::LoggedIn);
        assert!(plugin.execution().is_some());
        assert!(plugin.market_data().is_none());
    }
}
