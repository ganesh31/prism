//! Watches each order broker's P&L of the day for the daily loss limit
//! (docs/SPEC.md, Risk limits and kill switch).

use prism_broker::{BrokerError, ExecutionBroker};
use prism_core::Position;
use prism_feed::FeedBus;
use prism_oms::{READ_DEADLINE, day_pnl};
use rust_decimal::Decimal;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};
use tokio::time::MissedTickBehavior;

/// How often positions are read when no order update asks for it.
const REFRESH: Duration = Duration::from_secs(15);

/// While `in_use`, gives `check` the broker's id and its P&L of the day at
/// every tick of what it holds, every order update and every 15 s. Prices
/// are the feed's last, however old: better than counting no loss at all.
/// A broker that cannot be read keeps the positions it last had.
pub async fn watch(
    broker: Arc<dyn ExecutionBroker>,
    bus: Arc<FeedBus>,
    in_use: impl Fn() -> bool,
    check: impl Fn(&'static str, Decimal),
) {
    let mut ticks = bus.subscribe("daily loss");
    let mut updates = broker.order_updates();
    let mut updating = true;
    let mut every = tokio::time::interval(REFRESH);
    every.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut held: Vec<Position> = vec![];
    loop {
        let read = tokio::select! {
            tick = ticks.recv() => {
                let Some(tick) = tick else { return };
                let holds = |p: &Position| p.net_quantity != 0 && p.instrument == tick.instrument;
                if !held.iter().any(holds) {
                    continue;
                }
                false
            }
            update = updates.recv(), if updating => {
                if matches!(update, Err(RecvError::Closed)) {
                    updating = false;
                    continue;
                }
                // Missed updates change positions too, and one read takes in
                // every update that came before it.
                while matches!(updates.try_recv(), Ok(_) | Err(TryRecvError::Lagged(_))) {}
                true
            }
            _ = every.tick() => true,
        };
        if !in_use() {
            held.clear();
            continue;
        }
        if read {
            let positions = tokio::time::timeout(READ_DEADLINE, broker.positions());
            let late = |_| {
                let late = format!("no answer within {READ_DEADLINE:?}");
                Err(BrokerError::Network(late))
            };
            match positions.await.unwrap_or_else(late) {
                Ok(positions) => held = positions,
                Err(e) => {
                    tracing::debug!(broker = broker.id(), error = %e, "positions not read for the daily loss");
                }
            }
        }
        let price = |key: &_| bus.latest(key).map(|latest| latest.price);
        check(broker.id(), day_pnl(&held, price));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use prism_broker::BrokerResult;
    use prism_core::*;
    use rust_decimal_macros::dec;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::sync::broadcast;

    #[derive(Clone, Copy, PartialEq)]
    enum Reads {
        Answer,
        Fail,
        /// Accept the request and never answer.
        Stall,
    }

    struct Fake {
        id: &'static str,
        positions: Mutex<Vec<Position>>,
        reads: Mutex<Reads>,
        read: AtomicUsize,
        updates: broadcast::Sender<OrderUpdate>,
    }

    impl Fake {
        fn new(id: &'static str, positions: Vec<Position>) -> Arc<Self> {
            Arc::new(Self {
                id,
                positions: Mutex::new(positions),
                reads: Mutex::new(Reads::Answer),
                read: AtomicUsize::new(0),
                updates: broadcast::channel(2).0,
            })
        }

        fn hold(&self, positions: Vec<Position>) {
            *self.positions.lock().unwrap() = positions;
        }

        fn update(&self) {
            let update = OrderUpdate {
                broker_order_id: BrokerOrderId("1".into()),
                tag: None,
                status: OrderStatus::Complete,
                filled_quantity: 1,
                average_price: None,
                reason: None,
                time: chrono::DateTime::UNIX_EPOCH,
            };
            self.updates.send(update).unwrap();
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
            unreachable!()
        }
        async fn positions(&self) -> BrokerResult<Vec<Position>> {
            self.read.fetch_add(1, Ordering::Relaxed);
            let reads = *self.reads.lock().unwrap();
            match reads {
                Reads::Answer => Ok(self.positions.lock().unwrap().clone()),
                Reads::Fail => Err(BrokerError::RateLimited),
                Reads::Stall => std::future::pending().await,
            }
        }
        fn order_updates(&self) -> broadcast::Receiver<OrderUpdate> {
            self.updates.subscribe()
        }
    }

    fn nse(symbol: &str) -> InstrumentKey {
        InstrumentKey::new(Exchange::Nse, symbol)
    }

    /// Long, bought at 1500.
    fn long(symbol: &str, net_quantity: i64) -> Position {
        Position {
            instrument: nse(symbol),
            product: Product::Mis,
            net_quantity,
            average_price: dec!(1500),
            realized_pnl: dec!(0),
        }
    }

    type Checks = Arc<Mutex<Vec<(&'static str, Decimal)>>>;

    /// A watcher per broker on one bus, on a paused clock.
    struct Rig {
        bus: Arc<FeedBus>,
        checks: Checks,
        in_use: Arc<AtomicBool>,
    }

    impl Rig {
        async fn new(brokers: &[Arc<Fake>]) -> Self {
            let rig = Self {
                bus: Arc::default(),
                checks: Checks::default(),
                in_use: Arc::new(AtomicBool::new(true)),
            };
            for broker in brokers {
                let (checks, in_use) = (rig.checks.clone(), rig.in_use.clone());
                tokio::spawn(watch(
                    broker.clone(),
                    rig.bus.clone(),
                    move || in_use.load(Ordering::Relaxed),
                    move |id, pnl| checks.lock().unwrap().push((id, pnl)),
                ));
            }
            rig.settle().await;
            rig
        }

        /// Lets the watchers do what is waiting; returns what they checked
        /// since the last time.
        async fn settle(&self) -> Vec<Decimal> {
            tokio::time::sleep(Duration::from_millis(1)).await;
            let checks = std::mem::take(&mut *self.checks.lock().unwrap());
            checks.into_iter().map(|(_, pnl)| pnl).collect()
        }

        async fn tick(&self, symbol: &str, ltp: Decimal) -> Vec<Decimal> {
            self.bus.publish(Tick {
                instrument: nse(symbol),
                ltp,
                volume: None,
                time: chrono::DateTime::UNIX_EPOCH,
            });
            self.settle().await
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_tick_checks_what_is_held() {
        let paper = Fake::new("paper", vec![long("INFY", 100)]);
        let rig = Rig::new(&[paper]).await;
        assert_eq!(rig.tick("INFY", dec!(1450)).await, [dec!(-5000)]);
        assert_eq!(rig.tick("TCS", dec!(1450)).await, []);
    }

    #[tokio::test(start_paused = true)]
    async fn a_fill_is_counted_at_once() {
        let paper = Fake::new("paper", vec![]);
        let rig = Rig::new(std::slice::from_ref(&paper)).await;
        assert_eq!(rig.tick("INFY", dec!(1450)).await, []);
        paper.hold(vec![long("INFY", 10)]);
        paper.update();
        assert_eq!(rig.settle().await, [dec!(-500)]);
    }

    #[tokio::test(start_paused = true)]
    async fn missed_updates_still_read_the_positions() {
        let paper = Fake::new("paper", vec![]);
        let rig = Rig::new(std::slice::from_ref(&paper)).await;
        rig.tick("INFY", dec!(1450)).await;
        paper.hold(vec![long("INFY", 10)]);
        let before = paper.read.load(Ordering::Relaxed);
        // The channel holds two.
        for _ in 0..5 {
            paper.update();
        }
        assert_eq!(rig.settle().await.last(), Some(&dec!(-500)));
        // One read takes in every update before it.
        assert_eq!(paper.read.load(Ordering::Relaxed), before + 1);
    }

    #[tokio::test(start_paused = true)]
    async fn positions_are_read_every_15_seconds_without_updates() {
        let dhan = Fake::new("dhan_sandbox", vec![]);
        let rig = Rig::new(std::slice::from_ref(&dhan)).await;
        rig.tick("INFY", dec!(1450)).await;
        dhan.hold(vec![long("INFY", 10)]);
        tokio::time::sleep(Duration::from_secs(14)).await;
        assert_eq!(rig.settle().await, []);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(rig.settle().await, [dec!(-500)]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_broker_that_cannot_be_read_keeps_its_positions() {
        for reads in [Reads::Fail, Reads::Stall] {
            let dhan = Fake::new("dhan_sandbox", vec![long("INFY", 100)]);
            let rig = Rig::new(std::slice::from_ref(&dhan)).await;
            *dhan.reads.lock().unwrap() = reads;
            tokio::time::sleep(Duration::from_secs(21)).await;
            rig.settle().await;
            assert_eq!(dhan.read.load(Ordering::Relaxed), 2);
            assert_eq!(rig.tick("INFY", dec!(1450)).await, [dec!(-5000)]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_broker_not_in_use_is_not_read_or_checked() {
        let dhan = Fake::new("dhan_sandbox", vec![long("INFY", 100)]);
        let rig = Rig::new(std::slice::from_ref(&dhan)).await;
        rig.in_use.store(false, Ordering::Relaxed);
        assert_eq!(rig.tick("INFY", dec!(1450)).await, []);
        let before = dhan.read.load(Ordering::Relaxed);
        dhan.update();
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(rig.settle().await, []);
        assert_eq!(dhan.read.load(Ordering::Relaxed), before);

        // Back, with other positions by now: the old ones do not count.
        dhan.hold(vec![long("INFY", 10)]);
        rig.in_use.store(true, Ordering::Relaxed);
        assert_eq!(rig.tick("INFY", dec!(1440)).await, []);
        tokio::time::sleep(Duration::from_secs(15)).await;
        assert_eq!(rig.settle().await, [dec!(-600)]);
    }

    #[tokio::test(start_paused = true)]
    async fn each_broker_is_checked_alone() {
        let paper = Fake::new("paper", vec![long("INFY", 60)]);
        let dhan = Fake::new("dhan_sandbox", vec![long("INFY", 60)]);
        let rig = Rig::new(&[paper, dhan]).await;
        assert_eq!(
            rig.tick("INFY", dec!(1450)).await,
            [dec!(-3000), dec!(-3000)]
        );
    }
}
