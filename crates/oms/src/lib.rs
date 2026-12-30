//! Every order goes through the OMS: risk checks first, then the broker.
//!
//! The broker's order book is the record (docs/adr/0004): the OMS keeps no
//! order book of its own. It sends each new order to the route (the active
//! broker, or paper in paper mode; docs/adr/0005) with an [`OrderTag`], and
//! reads orders and positions back from that broker. An order is named by
//! `(broker, orderid)`, and a request for any broker but the route is
//! refused, so one broker's session never reaches another's orders.

mod active;
mod paper;
mod pnl;
mod risk;
mod trades;

pub use active::{ActiveBroker, ActiveError, BrokerChange, BrokerSettings, Switch};
pub use paper::{
    DayTimes, PAPER_ID, PaperBroker, PaperHours, PaperPlugin, REPLAY_ID, ReplayDay, paper_day,
};
pub use pnl::{DayPnl, PositionRow, Positions};
pub use risk::{Exceeded, RiskError, RiskLimits};
pub use trades::TradeRow;

use prism_broker::{BrokerError, ExecutionBroker, Tradability};
use prism_core::{
    BrokerOrder, BrokerOrderId, Exchange, InstrumentKey, NotTradable, OrderModify, OrderRequest,
    OrderStatus, OrderTag, OrderType, OrderUpdate, Position,
};
use prism_feed::{LastPrice, NoPrices};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;
use tokio::sync::{RwLock as AsyncRwLock, RwLockReadGuard, RwLockWriteGuard, broadcast, watch};

#[derive(Debug, thiserror::Error)]
pub enum OmsError {
    #[error("kill switch is on: no new orders or modifies")]
    Halted,
    #[error(transparent)]
    Risk(#[from] RiskError),
    #[error(transparent)]
    Broker(#[from] BrokerError),
    #[error("{requested} is not the active broker ({active} is); switch to it first")]
    NotActive {
        requested: String,
        active: &'static str,
    },
    #[error("no order {0} in the broker's order book")]
    NotFound(BrokerOrderId),
    #[error("order is {0:?}, not open")]
    NotOpen(OrderStatus),
    #[error("a broker switch or a replay start is taking too long: nothing was sent, try again")]
    HeldBack,
    #[error("a replay of {0} is running: only it can be traded until the replay stops")]
    NotReplayed(InstrumentKey),
    #[error("{instrument} {reason}")]
    NotTradable {
        instrument: InstrumentKey,
        reason: NotTradable,
    },
}

/// What became of a new order.
#[derive(Debug, Clone, PartialEq)]
pub enum Placed {
    /// The broker took it under this id.
    Accepted {
        broker: &'static str,
        orderid: BrokerOrderId,
    },
    /// The request failed and the broker could not say whether the order
    /// exists. It is not retried; the next look at the order book shows it
    /// if it was placed.
    Unknown {
        broker: &'static str,
        tag: OrderTag,
        reason: String,
    },
}

/// One row of an order book, with the broker that holds the order.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct OrderRow {
    pub broker: &'static str,
    #[serde(flatten)]
    pub order: BrokerOrder,
}

/// An order book, with the broker it was read from: a switch or
/// a replay may have changed the route since.
#[derive(Debug, Clone, PartialEq)]
pub struct Book<T> {
    pub broker: &'static str,
    pub rows: Vec<T>,
}

/// How long a broker gets to answer an order-book or positions read.
pub const READ_DEADLINE: Duration = Duration::from_secs(5);
/// How long a place, modify or cancel waits while they are held back.
pub const HOLD_DEADLINE: Duration = Duration::from_secs(10);

/// What a running replay puts in place of the route: its own paper broker,
/// the prices it plays, and the one instrument it plays.
#[derive(Clone)]
pub struct ReplayRoute {
    pub broker: Arc<dyn ExecutionBroker>,
    pub prices: Arc<dyn LastPrice>,
    pub instrument: InstrumentKey,
}

struct Route {
    /// The active broker, or paper. Swapped by [`ActiveBroker`].
    usual: Arc<dyn ExecutionBroker>,
    /// While set, orders go here and `usual` cannot be reached.
    replay: Option<ReplayRoute>,
}

/// The kill switch, and how often it was turned on since the start. The
/// number tells a new halt from the one somebody saw.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KillSwitch {
    pub halted: bool,
    pub halts: u64,
}

/// Something the app should show at once.
#[derive(Debug, Clone, PartialEq)]
pub enum RiskEvent {
    /// The kill switch went on or off.
    KillSwitch(KillSwitch),
    /// A new order or a modify was refused for going over a limit.
    Limit {
        exceeded: Exceeded,
        instrument: InstrumentKey,
        message: String,
    },
}

/// Holds back new places, modifies and cancels until it is dropped. See
/// [`Oms::hold`].
pub struct Hold<'a> {
    _admission: RwLockWriteGuard<'a, ()>,
    /// `None` if a request is still waiting for its broker's answer.
    quiet: Option<RwLockWriteGuard<'a, ()>>,
}

impl Hold<'_> {
    /// Whether no place, modify or cancel is on its way to a broker.
    pub fn is_quiet(&self) -> bool {
        self.quiet.is_some()
    }
}

/// A [`Hold`] with nothing on its way to a broker. See [`Oms::quiesce`].
pub struct Quiet<'a>(#[allow(dead_code)] Hold<'a>);

pub struct Oms {
    /// Where orders go and are read from.
    route: RwLock<Route>,
    routes: watch::Sender<u64>,
    /// Read by each place, modify and cancel from picking its broker to the
    /// broker's answer, retries included, so a replay cannot start midway.
    in_flight: AsyncRwLock<()>,
    /// Read by each of them just before it takes `in_flight`. Apart from it,
    /// so new ones can be held back also while an old one never ends.
    admission: AsyncRwLock<()>,
    /// Changed while the engine runs; each check reads them once.
    limits: RwLock<RiskLimits>,
    /// Values MARKET and SL-M orders for the order-value limit.
    prices: Arc<dyn LastPrice>,
    kill_switch: std::sync::Mutex<KillSwitch>,
    risks: broadcast::Sender<RiskEvent>,
    read_deadline: Duration,
    /// The symbol master's check; without one every instrument may be
    /// ordered (unit tests of other rules).
    tradability: Option<Arc<dyn Tradability>>,
}

impl Oms {
    pub fn new(route: Arc<dyn ExecutionBroker>, limits: RiskLimits) -> Self {
        Self {
            route: RwLock::new(Route {
                usual: route,
                replay: None,
            }),
            routes: watch::channel(0).0,
            in_flight: AsyncRwLock::default(),
            admission: AsyncRwLock::default(),
            limits: RwLock::new(limits),
            prices: Arc::new(NoPrices),
            kill_switch: Default::default(),
            risks: broadcast::channel(64).0,
            read_deadline: READ_DEADLINE,
            tradability: None,
        }
    }

    /// Values MARKET and SL-M orders at `prices` (the feed bus). Without
    /// it every such order is refused.
    pub fn with_prices(mut self, prices: Arc<dyn LastPrice>) -> Self {
        self.prices = prices;
        self
    }

    /// The risk limits, with the lot size, and the last price for orders
    /// that need one.
    fn check(&self, req: &OrderRequest, replay: Option<&ReplayRoute>) -> Result<(), RiskError> {
        let prices = replay.map_or(&self.prices, |r| &r.prices);
        let last_price = match req.order_type {
            OrderType::Market | OrderType::StopLossMarket => prices.last_price(&req.instrument),
            OrderType::Limit | OrderType::StopLoss => None,
        };
        let listed = self.tradability.as_ref();
        let lot_size = listed.and_then(|t| t.lot_size(&req.instrument));
        let checked = self.limits().check(req, last_price, lot_size);
        if let Err(e) = &checked
            && let Some(exceeded) = e.exceeded()
        {
            // No receiver is not an error.
            let _ = self.risks.send(RiskEvent::Limit {
                exceeded,
                instrument: req.instrument.clone(),
                message: e.to_string(),
            });
        }
        checked
    }

    pub fn limits(&self) -> RiskLimits {
        let limits = self.limits.read().unwrap_or_else(PoisonError::into_inner);
        limits.clone()
    }

    /// Puts `limits` in force from the next order or modify on. Orders
    /// already with a broker stay as they are.
    pub fn set_limits(&self, limits: RiskLimits) {
        *self.limits.write().unwrap_or_else(PoisonError::into_inner) = limits;
    }

    /// Refuses new orders for instruments the symbol master does not list,
    /// lists as data only, or has past expiry.
    pub fn with_tradability(mut self, check: Arc<dyn Tradability>) -> Self {
        self.tradability = Some(check);
        self
    }

    /// Bounds a broker read, so a broker that accepts a request and never
    /// answers cannot hold up the API.
    async fn read<T>(
        &self,
        f: impl std::future::Future<Output = prism_broker::BrokerResult<T>>,
    ) -> Result<T, OmsError> {
        match tokio::time::timeout(self.read_deadline, f).await {
            Ok(r) => Ok(r?),
            Err(_) => Err(OmsError::Broker(BrokerError::Network(format!(
                "no answer within {:?}",
                self.read_deadline
            )))),
        }
    }

    /// Where orders go now, and the replay if that is one. Read once per
    /// request, so its price and its broker never come from two routes.
    fn route(&self) -> (Arc<dyn ExecutionBroker>, Option<ReplayRoute>) {
        let route = self.route.read().unwrap_or_else(PoisonError::into_inner);
        let replay = route.replay.clone();
        let broker = replay.as_ref().map_or(&route.usual, |r| &r.broker);
        (broker.clone(), replay)
    }

    /// The broker orders go to now: a running replay's, else the usual one.
    pub fn broker(&self) -> Arc<dyn ExecutionBroker> {
        self.route().0
    }

    /// The active broker or paper, whether or not a replay hides it.
    pub fn usual_broker(&self) -> Arc<dyn ExecutionBroker> {
        let route = self.route.read().unwrap_or_else(PoisonError::into_inner);
        route.usual.clone()
    }

    /// Holds back new places, modifies and cancels while the result is kept,
    /// and waits for those under way, though no longer than a read may take:
    /// a broker may never answer.
    pub async fn hold(&self) -> Hold<'_> {
        let admission = self.admission.write().await;
        let quiet = tokio::time::timeout(self.read_deadline, self.in_flight.write());
        Hold {
            _admission: admission,
            quiet: quiet.await.ok(),
        }
    }

    /// A [`Self::hold`] for what must not begin while a request is under way:
    /// `None`, and nothing held back, if one does not finish in time.
    pub async fn quiesce(&self) -> Option<Quiet<'_>> {
        let hold = tokio::time::timeout(HOLD_DEADLINE, self.hold());
        hold.await.ok().filter(Hold::is_quiet).map(Quiet)
    }

    /// Lets a place, modify or cancel through once nothing holds them back.
    /// Kept until the broker has answered.
    async fn admitted(&self) -> Result<RwLockReadGuard<'_, ()>, OmsError> {
        let admitted = async {
            let _open = self.admission.read().await;
            self.in_flight.read().await
        };
        let admitted = tokio::time::timeout(HOLD_DEADLINE, admitted).await;
        admitted.map_err(|_| OmsError::HeldBack)
    }

    /// Sends every order to a replay's paper broker, and reads the books
    /// from it, until [`Self::end_replay`]. The usual broker cannot be
    /// reached meanwhile, not even by a request that picked it before: that
    /// is what `_quiet` is for. A switch made now shows once the replay ends.
    pub fn start_replay(&self, _quiet: &Quiet<'_>, replay: ReplayRoute) {
        self.set_replay(Some(replay));
    }

    /// Sends orders to the usual broker again. An order still on its way to
    /// the replay's paper broker ends up in its discarded book.
    pub fn end_replay(&self) {
        self.set_replay(None);
    }

    fn set_replay(&self, replay: Option<ReplayRoute>) {
        let mut route = self.route.write().unwrap_or_else(PoisonError::into_inner);
        let changed = route.replay.is_some() || replay.is_some();
        route.replay = replay;
        if changed {
            self.routes.send_modify(|n| *n += 1);
        }
    }

    /// Points the OMS at another broker; returns the previous one's id.
    fn set_route(&self, broker: Arc<dyn ExecutionBroker>) -> &'static str {
        let mut route = self.route.write().unwrap_or_else(PoisonError::into_inner);
        let previous = route.usual.id();
        let changed = route.replay.is_none() && !Arc::ptr_eq(&route.usual, &broker);
        route.usual = broker;
        if changed {
            self.routes.send_modify(|n| *n += 1);
        }
        if previous != route.usual.id() {
            tracing::info!(
                from = previous,
                to = route.usual.id(),
                "order broker switched"
            );
        }
        previous
    }

    /// The route, if it is `broker`.
    fn route_for(
        &self,
        broker: &str,
    ) -> Result<(Arc<dyn ExecutionBroker>, Option<ReplayRoute>), OmsError> {
        let (route, replay) = self.route();
        if route.id() == broker {
            Ok((route, replay))
        } else {
            Err(OmsError::NotActive {
                requested: broker.to_owned(),
                active: route.id(),
            })
        }
    }

    /// Places an order at the route. Sending the same `tag` again never
    /// places a second order: the broker dedupes on it. With no tag the OMS
    /// makes one. MARKET and SL-M orders are valued at the feed's last
    /// price (see [`Oms::with_prices`]).
    pub async fn submit(
        &self,
        req: &OrderRequest,
        tag: Option<OrderTag>,
    ) -> Result<Placed, OmsError> {
        let _in_flight = self.admitted().await?;
        // Taken once, so a switch mid-call cannot split the order.
        let (broker, replay) = self.route();
        // A repeat places nothing new, so nothing that stops new orders
        // stops it.
        if let Some(tag) = &tag
            && let Some(orderid) = broker.find_tag(tag).await?
        {
            return Ok(Placed::Accepted {
                broker: broker.id(),
                orderid,
            });
        }
        if self.is_halted() {
            return Err(OmsError::Halted);
        }
        if let Some(r) = &replay
            && r.instrument != req.instrument
        {
            return Err(OmsError::NotReplayed(r.instrument.clone()));
        }
        if let Some(check) = &self.tradability {
            match check.tradable(&req.instrument) {
                // It has candles for the day played, so it traded then. An
                // index never does, listed or not.
                Err(NotTradable::Unknown | NotTradable::Expired(_))
                    if replay.is_some() && req.instrument.exchange != Exchange::NseIndex => {}
                other => other.map_err(|reason| OmsError::NotTradable {
                    instrument: req.instrument.clone(),
                    reason,
                })?,
            }
        }
        self.check(req, replay.as_ref())?;
        let tag = tag.unwrap_or_default();
        match broker.place_order(&tag, req).await {
            Ok(orderid) => {
                tracing::info!(broker = broker.id(), order = %orderid, instrument = %req.instrument, "order placed");
                Ok(Placed::Accepted {
                    broker: broker.id(),
                    orderid,
                })
            }
            // The broker may still have the order, so it is neither
            // rejected nor sent again.
            Err(e @ (BrokerError::Network(_) | BrokerError::Decode(_))) => {
                tracing::warn!(broker = broker.id(), tag = %tag, error = %e, "order outcome unknown");
                Ok(Placed::Unknown {
                    broker: broker.id(),
                    tag,
                    reason: e.to_string(),
                })
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Changes an open order's price, trigger price or quantity at `broker`,
    /// which must be the route. The order keeps its id, and the changed
    /// order passes the risk limits again.
    pub async fn modify(
        &self,
        broker: &str,
        orderid: &BrokerOrderId,
        change: &OrderModify,
    ) -> Result<BrokerOrder, OmsError> {
        let _in_flight = self.admitted().await?;
        if self.is_halted() {
            return Err(OmsError::Halted);
        }
        let (route, replay) = self.route_for(broker)?;
        let mut order = self.open_order(route.as_ref(), orderid).await?;
        // It may have been turned on during the read.
        if self.is_halted() {
            return Err(OmsError::Halted);
        }
        let updated = change
            .apply_to(&order.request)
            .map_err(RiskError::Invalid)?;
        self.check(&updated, replay.as_ref())?;
        route.modify_order(orderid, &updated).await?;
        order.request = updated;
        Ok(order)
    }

    /// Asks `broker`, which must be the route, to cancel an open order.
    /// Allowed while the kill switch is on. If the order book cannot be
    /// read, the cancel is sent anyway, so you can always reduce risk.
    pub async fn cancel(&self, broker: &str, orderid: &BrokerOrderId) -> Result<(), OmsError> {
        let _in_flight = self.admitted().await?;
        let (route, _) = self.route_for(broker)?;
        match self.open_order(route.as_ref(), orderid).await {
            Ok(_) => {}
            Err(OmsError::Broker(e)) => {
                tracing::warn!(broker, order = %orderid, error = %e, "order book unreadable; sending the cancel anyway");
            }
            Err(e) => return Err(e),
        }
        Ok(route.cancel_order(orderid).await?)
    }

    /// The route's order book, including orders placed outside Prism.
    pub async fn orders(&self) -> Result<Book<OrderRow>, OmsError> {
        let route = self.broker();
        let broker = route.id();
        let orders = self.read(route.orders()).await?.into_iter();
        Ok(Book {
            broker,
            rows: orders.map(|order| OrderRow { broker, order }).collect(),
        })
    }

    /// The route's fills of today, newest first.
    pub async fn trades(&self) -> Result<Book<TradeRow>, OmsError> {
        let route = self.broker();
        let broker = route.id();
        let orders = self.read(route.orders()).await?;
        let mut rows: Vec<_> = orders
            .iter()
            .filter_map(|order| TradeRow::of(broker, order))
            .collect();
        rows.sort_by_key(|trade| std::cmp::Reverse(trade.time));
        Ok(Book { broker, rows })
    }

    /// The number of the route, raised each time orders go to another broker
    /// or replay from then on.
    pub fn route_changes(&self) -> watch::Receiver<u64> {
        self.routes.subscribe()
    }

    /// `book` at the latest prices, without asking its broker. `None` once
    /// orders go to another one.
    pub fn revalue(&self, book: &Positions) -> Option<Positions> {
        let (route, replay) = self.route();
        (route.id() == book.broker).then(|| {
            let positions = book.rows.iter().map(|row| row.position.clone());
            self.value(book.broker, positions, replay.as_ref())
        })
    }

    /// The route's positions, each valued at the last price, and their total.
    pub async fn positions(&self) -> Result<Positions, OmsError> {
        let (route, replay) = self.route();
        let positions = self.read(route.positions()).await?.into_iter();
        Ok(self.value(route.id(), positions, replay.as_ref()))
    }

    fn value(
        &self,
        broker: &'static str,
        positions: impl Iterator<Item = Position>,
        replay: Option<&ReplayRoute>,
    ) -> Positions {
        let prices = replay.map_or(&self.prices, |r| &r.prices);
        let value = |position: Position| {
            let price = prices.latest(&position.instrument);
            PositionRow::new(broker, position, price)
        };
        let rows: Vec<_> = positions.map(value).collect();
        Positions {
            broker,
            total: DayPnl::of(&rows),
            rows,
        }
    }

    /// Orders at the usual broker that may still change. The app warns before a
    /// switch while there are any: they keep running at this broker but
    /// leave Prism's view.
    pub async fn open_orders(&self) -> Result<usize, OmsError> {
        Ok(self
            .read(self.usual_broker().orders())
            .await?
            .iter()
            .filter(|o| !o.status.is_final())
            .count())
    }

    /// The route's order updates. Each stream carries one broker's orders
    /// only; after a switch, subscribe again.
    pub fn order_updates(&self) -> (&'static str, broadcast::Receiver<OrderUpdate>) {
        let route = self.broker();
        (route.id(), route.order_updates())
    }

    /// Kill switch changes and refusals by a limit, from now on.
    pub fn risk_events(&self) -> broadcast::Receiver<RiskEvent> {
        self.risks.subscribe()
    }

    pub fn halt(&self) {
        let mut switch = self.switch();
        switch.halts += 1;
        self.set_halted(&mut switch, true);
        tracing::warn!("kill switch on");
    }

    pub fn resume(&self) {
        self.set_halted(&mut self.switch(), false);
    }

    /// Turns the kill switch off, unless it was turned on again after the
    /// time `seen`: whoever asks did not know of that. Whether it is off.
    pub fn resume_after(&self, seen: u64) -> bool {
        let mut switch = self.switch();
        if switch.halted && switch.halts != seen {
            return false;
        }
        self.set_halted(&mut switch, false);
        true
    }

    /// The event is sent under the lock, so the last one is always right.
    fn set_halted(&self, switch: &mut KillSwitch, halted: bool) {
        if switch.halted != halted {
            switch.halted = halted;
            let _ = self.risks.send(RiskEvent::KillSwitch(*switch));
        }
    }

    pub fn is_halted(&self) -> bool {
        self.switch().halted
    }

    pub fn kill_switch(&self) -> KillSwitch {
        *self.switch()
    }

    fn switch(&self) -> std::sync::MutexGuard<'_, KillSwitch> {
        let switch = self.kill_switch.lock();
        switch.unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    async fn open_order(
        &self,
        broker: &dyn ExecutionBroker,
        orderid: &BrokerOrderId,
    ) -> Result<BrokerOrder, OmsError> {
        let order = self
            .read(broker.orders())
            .await?
            .into_iter()
            .find(|o| &o.broker_order_id == orderid)
            .ok_or_else(|| OmsError::NotFound(orderid.clone()))?;
        match order.status {
            OrderStatus::Open => Ok(order),
            other => Err(OmsError::NotOpen(other)),
        }
    }
}

#[cfg(test)]
pub(crate) mod testing {
    //! A broker whose orders rest until told otherwise, for tests.

    use super::*;
    use async_trait::async_trait;
    use prism_broker::BrokerResult;
    use prism_core::{Exchange, InstrumentKey, OrderType, Product, Side, Validity};
    use rust_decimal::Decimal;
    use std::sync::Mutex;

    pub fn limit_buy(qty: u32, price: Decimal) -> OrderRequest {
        OrderRequest {
            instrument: InstrumentKey::new(Exchange::Nse, "INFY"),
            side: Side::Buy,
            quantity: qty,
            order_type: OrderType::Limit,
            product: Product::Mis,
            price: Some(price),
            trigger_price: None,
            validity: Validity::Day,
            strategy: None,
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub enum Reads {
        Answer,
        Fail,
        Slow(Duration),
        /// Accept the request and never answer.
        Stall,
    }

    pub struct Resting {
        pub id: &'static str,
        pub orders: Mutex<Vec<BrokerOrder>>,
        pub held: Mutex<Vec<Position>>,
        pub modified: Mutex<Vec<OrderRequest>>,
        pub cancelled: Mutex<Vec<BrokerOrderId>>,
        /// The next place fails with this error.
        pub fail_next: Mutex<Option<BrokerError>>,
        /// How long a place, modify or cancel takes.
        pub slow: Mutex<Duration>,
        /// How order-book and positions reads behave.
        pub reads: Mutex<Reads>,
        pub updates: broadcast::Sender<OrderUpdate>,
    }

    impl Resting {
        pub fn new(id: &'static str) -> Arc<Self> {
            Arc::new(Self {
                id,
                orders: Mutex::default(),
                held: Mutex::default(),
                modified: Mutex::default(),
                cancelled: Mutex::default(),
                fail_next: Mutex::default(),
                slow: Mutex::default(),
                reads: Mutex::new(Reads::Answer),
                updates: broadcast::channel(16).0,
            })
        }

        fn push(&self, tag: Option<OrderTag>, req: OrderRequest) -> BrokerOrderId {
            let mut orders = self.orders.lock().unwrap();
            let id = BrokerOrderId(format!("{}-{}", self.id, orders.len() + 1));
            orders.push(BrokerOrder {
                broker_order_id: id.clone(),
                tag,
                request: req,
                status: OrderStatus::Open,
                filled_quantity: 0,
                average_price: None,
                reason: None,
                updated_at: None,
            });
            id
        }

        /// An order placed outside Prism, as the broker's own app would.
        pub fn add_outside_order(&self, req: OrderRequest) -> BrokerOrderId {
            self.push(None, req)
        }

        async fn work(&self) {
            let slow = *self.slow.lock().unwrap();
            if !slow.is_zero() {
                tokio::time::sleep(slow).await;
            }
        }

        async fn read(&self) -> BrokerResult<()> {
            let mode = *self.reads.lock().unwrap();
            match mode {
                Reads::Answer => Ok(()),
                Reads::Fail => Err(BrokerError::RateLimited),
                Reads::Slow(wait) => {
                    tokio::time::sleep(wait).await;
                    Ok(())
                }
                Reads::Stall => std::future::pending().await,
            }
        }

        pub fn set_status(&self, id: &BrokerOrderId, status: OrderStatus) {
            for o in self.orders.lock().unwrap().iter_mut() {
                if &o.broker_order_id == id {
                    o.status = status;
                }
            }
        }
    }

    #[async_trait]
    impl ExecutionBroker for Resting {
        fn id(&self) -> &'static str {
            self.id
        }
        async fn place_order(
            &self,
            tag: &OrderTag,
            req: &OrderRequest,
        ) -> BrokerResult<BrokerOrderId> {
            self.work().await;
            if let Some(e) = self.fail_next.lock().unwrap().take() {
                return Err(e);
            }
            let existing = self
                .orders
                .lock()
                .unwrap()
                .iter()
                .find(|o| o.tag == Some(*tag))
                .map(|o| o.broker_order_id.clone());
            Ok(existing.unwrap_or_else(|| self.push(Some(*tag), req.clone())))
        }
        async fn modify_order(
            &self,
            id: &BrokerOrderId,
            updated: &OrderRequest,
        ) -> BrokerResult<()> {
            self.work().await;
            for o in self.orders.lock().unwrap().iter_mut() {
                if &o.broker_order_id == id {
                    o.request = updated.clone();
                }
            }
            self.modified.lock().unwrap().push(updated.clone());
            Ok(())
        }
        async fn cancel_order(&self, id: &BrokerOrderId) -> BrokerResult<()> {
            self.work().await;
            self.set_status(id, OrderStatus::Cancelled);
            self.cancelled.lock().unwrap().push(id.clone());
            Ok(())
        }
        async fn orders(&self) -> BrokerResult<Vec<BrokerOrder>> {
            self.read().await?;
            Ok(self.orders.lock().unwrap().clone())
        }
        async fn positions(&self) -> BrokerResult<Vec<Position>> {
            self.read().await?;
            Ok(self.held.lock().unwrap().clone())
        }
        fn order_updates(&self) -> broadcast::Receiver<OrderUpdate> {
            self.updates.subscribe()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::paper::testing::paper;
    use super::testing::{Reads, Resting, limit_buy};
    use super::*;
    use prism_core::{Exchange, InstrumentKey};
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;

    fn paper_oms() -> Oms {
        Oms::new(paper(), RiskLimits::default())
    }

    fn accepted(p: Placed) -> (&'static str, BrokerOrderId) {
        match p {
            Placed::Accepted { broker, orderid } => (broker, orderid),
            other => panic!("expected accepted, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn paper_order_then_kill_switch() {
        let oms = paper_oms();
        let placed = oms.submit(&limit_buy(10, dec!(100)), None).await;
        let (broker, id) = accepted(placed.unwrap());
        assert_eq!(broker, "paper");
        let rows = oms.orders().await.unwrap().rows;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].broker, "paper");
        assert_eq!(rows[0].order.broker_order_id, id);
        assert_eq!(rows[0].order.status, OrderStatus::Open);

        oms.halt();
        assert!(matches!(
            oms.submit(&limit_buy(1, dec!(100)), None).await,
            Err(OmsError::Halted)
        ));
    }

    #[tokio::test]
    async fn a_known_tag_is_answered_before_any_check() {
        let oms = paper_oms();
        let tag = OrderTag::new();
        let placed = oms.submit(&limit_buy(10, dec!(100)), Some(tag)).await;
        let first = accepted(placed.unwrap());
        oms.halt();
        // No longer allowed, nor priced; it is there all the same.
        let market = OrderRequest {
            order_type: OrderType::Market,
            price: None,
            ..limit_buy(10, dec!(100))
        };
        let again = oms.submit(&market, Some(tag)).await;
        assert_eq!(accepted(again.unwrap()), first);
        let new = oms.submit(&market, Some(OrderTag::new())).await;
        assert!(matches!(new, Err(OmsError::Halted)));
    }

    /// Knows INFY and one option, and treats NIFTY's index as data only.
    struct Master;
    impl Tradability for Master {
        fn tradable(&self, key: &InstrumentKey) -> Result<(), NotTradable> {
            match key.symbol.as_str() {
                "INFY" | "NIFTY29DEC2624000CE" => Ok(()),
                "NIFTY" => Err(NotTradable::DataOnly),
                _ => Err(NotTradable::Unknown),
            }
        }
        fn lot_size(&self, key: &InstrumentKey) -> Option<u32> {
            Some(if key.exchange == Exchange::Nfo { 65 } else { 1 })
        }
    }

    #[tokio::test]
    async fn a_modify_past_a_limit_leaves_the_order_as_it_was() {
        let broker = Resting::new("dhan_sandbox");
        let oms =
            Oms::new(broker.clone(), RiskLimits::default()).with_tradability(Arc::new(Master));
        let mut lot = limit_buy(65, dec!(10));
        lot.instrument = InstrumentKey::new(Exchange::Nfo, "NIFTY29DEC2624000CE");
        let (_, id) = accepted(oms.submit(&lot, None).await.unwrap());
        for quantity in [66, 21 * 65] {
            let change = OrderModify {
                quantity: Some(quantity),
                ..OrderModify::default()
            };
            let refused = oms.modify("dhan_sandbox", &id, &change).await;
            assert!(matches!(refused, Err(OmsError::Risk(_))), "{quantity}");
        }
        assert_eq!(broker.orders.lock().unwrap()[0].request.quantity, 65);
        assert!(broker.modified.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn orders_need_a_tradable_instrument() {
        let oms = paper_oms().with_tradability(Arc::new(Master));
        assert!(oms.submit(&limit_buy(1, dec!(100)), None).await.is_ok());
        for (symbol, reason) in [
            ("NIFTY", NotTradable::DataOnly),
            ("TCS", NotTradable::Unknown),
        ] {
            let mut req = limit_buy(1, dec!(100));
            req.instrument.symbol = symbol.into();
            match oms.submit(&req, None).await {
                Err(OmsError::NotTradable { reason: r, .. }) => assert_eq!(r, reason),
                other => panic!("{symbol}: {other:?}"),
            }
        }
        // Refused before paper saw them.
        assert_eq!(oms.orders().await.unwrap().rows.len(), 1);
    }

    struct At(Decimal);
    impl LastPrice for At {
        fn last_price(&self, _: &InstrumentKey) -> Option<Decimal> {
            Some(self.0)
        }
    }

    /// A price too old for an order.
    struct Old(Decimal);
    impl LastPrice for Old {
        fn last_price(&self, _: &InstrumentKey) -> Option<Decimal> {
            None
        }
        fn latest(&self, _: &InstrumentKey) -> Option<Decimal> {
            Some(self.0)
        }
    }

    #[tokio::test]
    async fn a_replays_positions_are_valued_at_its_prices() {
        let infy = |net_quantity, average_price| Position {
            instrument: limit_buy(1, dec!(1)).instrument,
            product: prism_core::Product::Cnc,
            net_quantity,
            average_price,
            last_price: None,
            realized_pnl: dec!(0),
        };
        let sandbox = Resting::new("sandbox");
        *sandbox.held.lock().unwrap() = vec![infy(100, dec!(50))];
        let prices = Arc::new(Old(dec!(45)));
        let oms = Oms::new(sandbox, RiskLimits::default()).with_prices(prices);
        let usual = oms.positions().await.unwrap();
        assert_eq!((usual.broker, usual.rows.len()), ("sandbox", 1));
        assert_eq!(usual.rows[0].position.last_price, Some(dec!(45)));
        assert_eq!(usual.total.pnl, dec!(-500));

        let played = Resting::new(REPLAY_ID);
        *played.held.lock().unwrap() = vec![infy(10, dec!(100))];
        oms.set_replay(Some(ReplayRoute {
            broker: played,
            ..replay_of(infy(1, dec!(1)).instrument, dec!(110))
        }));
        let replay = oms.positions().await.unwrap();
        assert_eq!((replay.broker, replay.rows.len()), (REPLAY_ID, 1));
        assert_eq!(replay.rows[0].pnl, Some(dec!(100)));
        assert_eq!(replay.total.pnl, dec!(100));
    }

    #[tokio::test]
    async fn trades_are_newest_first_and_the_routes_own() {
        let at = |s: i64| chrono::DateTime::from_timestamp(1_800_000_000 + s, 0);
        let fill = |broker: &Resting, time| {
            let id = broker.add_outside_order(limit_buy(1, dec!(10)));
            let mut orders = broker.orders.lock().unwrap();
            let order = orders.last_mut().unwrap();
            (order.status, order.filled_quantity) = (OrderStatus::Complete, 1);
            order.updated_at = time;
            id
        };
        let sandbox = Resting::new("sandbox");
        let ids = [at(5), None, at(9)].map(|time| fill(&sandbox, time));
        sandbox.add_outside_order(limit_buy(1, dec!(10)));
        let oms = Oms::new(sandbox, RiskLimits::default());
        let book = oms.trades().await.unwrap();
        assert_eq!(book.broker, "sandbox");
        let order: Vec<_> = book.rows.iter().map(|t| &t.broker_order_id).collect();
        assert_eq!(order, [&ids[2], &ids[0], &ids[1]], "no time goes last");

        let played = Resting::new(REPLAY_ID);
        let id = fill(&played, at(1));
        oms.set_replay(Some(ReplayRoute {
            broker: played,
            ..replay_of(limit_buy(1, dec!(1)).instrument, dec!(110))
        }));
        let replay = oms.trades().await.unwrap();
        assert_eq!((replay.broker, replay.rows.len()), (REPLAY_ID, 1));
        assert_eq!(replay.rows[0].broker, REPLAY_ID);
        assert_eq!(replay.rows[0].broker_order_id, id);
    }

    fn replay_of(instrument: InstrumentKey, price: Decimal) -> ReplayRoute {
        let prices = Arc::new(At(price));
        ReplayRoute {
            broker: Resting::new(REPLAY_ID),
            prices,
            instrument,
        }
    }

    #[tokio::test]
    async fn a_replay_hides_the_active_broker() {
        let sandbox = Resting::new("sandbox");
        let oms = Oms::new(sandbox.clone(), RiskLimits::default());
        let placed = oms.submit(&limit_buy(1, dec!(10)), None).await;
        let (_, resting) = accepted(placed.unwrap());

        oms.set_replay(Some(replay_of(limit_buy(1, dec!(1)).instrument, dec!(50))));
        let market = OrderRequest {
            order_type: OrderType::Market,
            price: None,
            ..limit_buy(2, dec!(1))
        };
        let (broker, _) = accepted(oms.submit(&market, None).await.unwrap());
        assert_eq!(broker, REPLAY_ID);
        assert_eq!(oms.orders().await.unwrap().rows[0].order.request, market);
        assert!(matches!(
            oms.cancel("sandbox", &resting).await,
            Err(OmsError::NotActive {
                active: REPLAY_ID,
                ..
            })
        ));
        assert_eq!(sandbox.orders.lock().unwrap().len(), 1);
        // Its open order still counts when a switch would leave it behind.
        assert_eq!(oms.open_orders().await.unwrap(), 1);

        // The kill switch and the limits hold in a replay too.
        let too_many = limit_buy(RiskLimits::default().max_quantity + 1, dec!(1));
        assert!(matches!(
            oms.submit(&too_many, None).await,
            Err(OmsError::Risk(_))
        ));
        oms.halt();
        assert!(matches!(
            oms.submit(&market, None).await,
            Err(OmsError::Halted)
        ));
        oms.resume();

        // A switch made meanwhile waits for the replay to end.
        oms.set_route(Resting::new("other"));
        assert_eq!(oms.broker().id(), REPLAY_ID);
        oms.set_replay(None);
        assert_eq!(oms.broker().id(), "other");
        assert!(matches!(
            oms.submit(&market, None).await,
            Err(OmsError::Risk(RiskError::NoPrice))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn a_book_names_the_broker_it_was_read_from() {
        let sandbox = Resting::new("sandbox");
        let oms = Oms::new(sandbox.clone(), RiskLimits::default());
        let start = async || {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let quiet = oms.quiesce().await.unwrap();
            let infy = limit_buy(1, dec!(1)).instrument;
            oms.start_replay(&quiet, replay_of(infy, dec!(50)));
        };
        // The replay starts while the sandbox is being read.
        *sandbox.reads.lock().unwrap() = Reads::Slow(Duration::from_secs(1));
        let (book, ()) = tokio::join!(oms.orders(), start());
        assert_eq!(book.unwrap().broker, "sandbox");
        assert_eq!(oms.orders().await.unwrap().broker, REPLAY_ID);

        oms.end_replay();
        let (book, ()) = tokio::join!(oms.positions(), start());
        assert_eq!(book.unwrap().broker, "sandbox");
        assert_eq!(oms.positions().await.unwrap().broker, REPLAY_ID);
    }

    #[tokio::test(start_paused = true)]
    async fn a_replay_waits_for_requests_already_at_the_broker() {
        let sandbox = Resting::new("sandbox");
        let oms = Oms::new(sandbox.clone(), RiskLimits::default());
        let req = limit_buy(1, dec!(10));
        let (_, id) = accepted(oms.submit(&req, None).await.unwrap());
        let start = async || {
            let quiet = oms.quiesce().await.unwrap();
            oms.start_replay(&quiet, replay_of(req.instrument.clone(), dec!(50)));
        };
        let change = OrderModify {
            price: Some(dec!(11)),
            ..OrderModify::default()
        };
        // Each has picked the sandbox and waits for an answer from it.
        *sandbox.slow.lock().unwrap() = Duration::from_secs(1);
        let begun = tokio::time::Instant::now();
        let (placed, ()) = tokio::join!(oms.submit(&req, None), start());
        assert_eq!(accepted(placed.unwrap()).0, "sandbox");
        assert_eq!(begun.elapsed(), Duration::from_secs(1));
        assert_eq!(oms.broker().id(), REPLAY_ID);

        oms.end_replay();
        let (modified, ()) = tokio::join!(oms.modify("sandbox", &id, &change), start());
        modified.unwrap();
        assert_eq!(oms.broker().id(), REPLAY_ID);

        oms.end_replay();
        let (cancelled, ()) = tokio::join!(oms.cancel("sandbox", &id), start());
        cancelled.unwrap();
        assert_eq!(oms.broker().id(), REPLAY_ID);

        // One that comes while the replay waits to start goes to the replay.
        oms.end_replay();
        let (_, (), late) = tokio::join!(oms.submit(&req, None), start(), oms.submit(&req, None),);
        assert_eq!(accepted(late.unwrap()).0, REPLAY_ID);

        // A broker that never answers holds up neither the start nor, after
        // it gives up, anything else.
        oms.end_replay();
        *sandbox.slow.lock().unwrap() = Duration::from_secs(3600);
        let mut stuck = std::pin::pin!(oms.submit(&req, None));
        tokio::select! {
            biased;
            _ = &mut stuck => panic!("answered"),
            quiet = oms.quiesce() => assert!(quiet.is_none()),
        }
        assert_eq!(oms.broker().id(), "sandbox");
        *sandbox.slow.lock().unwrap() = Duration::ZERO;
        accepted(oms.submit(&req, None).await.unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn new_requests_wait_behind_a_hung_one_but_not_for_ever() {
        let sandbox = Resting::new("sandbox");
        let oms = Oms::new(sandbox.clone(), RiskLimits::default());
        let req = limit_buy(1, dec!(10));
        let (_, id) = accepted(oms.submit(&req, None).await.unwrap());
        *sandbox.slow.lock().unwrap() = Duration::from_secs(3600);
        let mut stuck = std::pin::pin!(oms.submit(&req, None));
        let hold = tokio::select! {
            biased;
            _ = &mut stuck => panic!("answered"),
            hold = oms.hold() => hold,
        };
        assert!(!hold.is_quiet());
        *sandbox.slow.lock().unwrap() = Duration::ZERO;

        let begun = tokio::time::Instant::now();
        let change = OrderModify {
            price: Some(dec!(11)),
            ..OrderModify::default()
        };
        let (placed, modified, cancelled) = tokio::join!(
            oms.submit(&req, None),
            oms.modify("sandbox", &id, &change),
            oms.cancel("sandbox", &id),
        );
        assert!(matches!(placed, Err(OmsError::HeldBack)));
        assert!(matches!(modified, Err(OmsError::HeldBack)));
        assert!(matches!(cancelled, Err(OmsError::HeldBack)));
        assert_eq!(begun.elapsed(), HOLD_DEADLINE);

        drop(hold);
        accepted(oms.submit(&req, None).await.unwrap());
    }

    #[tokio::test]
    async fn a_contract_since_expired_trades_in_its_replay_but_an_index_does_not() {
        let oms = paper_oms().with_tradability(Arc::new(Master));
        for (exchange, symbol, ok) in [
            (Exchange::Nse, "TCS", true),
            (Exchange::Nse, "NIFTY", false),
            // Not in the master.
            (Exchange::NseIndex, "BANKNIFTY", false),
        ] {
            let mut req = limit_buy(1, dec!(100));
            req.instrument = InstrumentKey::new(exchange, symbol);
            oms.set_replay(Some(replay_of(req.instrument.clone(), dec!(100))));
            assert_eq!(oms.submit(&req, None).await.is_ok(), ok, "{symbol}");
        }
    }

    #[tokio::test]
    async fn the_order_book_is_the_brokers() {
        let broker = Resting::new("sandbox");
        let oms = Oms::new(broker.clone(), RiskLimits::default());
        let theirs = broker.add_outside_order(limit_buy(3, dec!(50)));
        let placed = oms.submit(&limit_buy(1, dec!(10)), None).await;
        let (_, ours) = accepted(placed.unwrap());
        let rows = oms.orders().await.unwrap().rows;
        let ids: Vec<_> = rows.iter().map(|r| &r.order.broker_order_id).collect();
        assert_eq!(ids, [&theirs, &ours]);
        assert_eq!(rows[0].order.tag, None, "placed outside Prism");
        assert!(rows[1].order.tag.is_some());
        assert!(rows.iter().all(|r| r.broker == "sandbox"));
        let json = serde_json::to_value(&rows[1]).unwrap();
        assert_eq!(json["broker"], "sandbox");
        assert_eq!(json["broker_order_id"], ours.0);
    }

    #[tokio::test]
    async fn a_repeated_tag_places_one_order() {
        let oms = paper_oms();
        let tag = OrderTag::new();
        let req = limit_buy(10, dec!(100));
        let a = oms.submit(&req, Some(tag)).await.unwrap();
        let b = oms.submit(&req, Some(tag)).await.unwrap();
        assert_eq!(a, b);
        assert_eq!(oms.orders().await.unwrap().rows.len(), 1);
    }

    #[tokio::test]
    async fn an_unconfirmed_order_is_unknown_and_not_retried() {
        let broker = Resting::new("sandbox");
        let oms = Oms::new(broker.clone(), RiskLimits::default());
        *broker.fail_next.lock().unwrap() = Some(BrokerError::Network("timed out".into()));
        let tag = OrderTag::new();
        let placed = oms.submit(&limit_buy(1, dec!(10)), Some(tag)).await;
        assert!(matches!(
            placed.unwrap(),
            Placed::Unknown { broker: "sandbox", tag: t, .. } if t == tag
        ));
        assert!(
            broker.orders.lock().unwrap().is_empty(),
            "no second attempt"
        );

        // A rejection is an error, not unknown.
        *broker.fail_next.lock().unwrap() = Some(BrokerError::Rejected("no margin".into()));
        assert!(matches!(
            oms.submit(&limit_buy(1, dec!(10)), None).await,
            Err(OmsError::Broker(BrokerError::Rejected(_)))
        ));
    }

    #[tokio::test]
    async fn order_value_limit_blocks_fat_finger() {
        let oms = paper_oms();
        let err = oms
            .submit(&limit_buy(5_000, dec!(1500)), None)
            .await
            .unwrap_err();
        assert!(matches!(err, OmsError::Risk(RiskError::OrderValue { .. })));
        assert!(oms.orders().await.unwrap().rows.is_empty());
    }

    fn market_buy(qty: u32) -> OrderRequest {
        OrderRequest {
            order_type: OrderType::Market,
            price: None,
            ..limit_buy(qty, dec!(1))
        }
    }

    fn slm_buy(qty: u32, trigger: Decimal) -> OrderRequest {
        OrderRequest {
            order_type: OrderType::StopLossMarket,
            price: None,
            trigger_price: Some(trigger),
            ..limit_buy(qty, dec!(1))
        }
    }

    /// INFY at `ltp`, ticked `age_secs` ago.
    fn tick_infy(bus: &prism_feed::FeedBus, ltp: Decimal, age_secs: i64) {
        bus.publish(prism_core::Tick {
            instrument: InstrumentKey::new(Exchange::Nse, "INFY"),
            ltp,
            volume: None,
            time: chrono::Utc::now() - chrono::Duration::seconds(age_secs),
            previous_close: None,
        });
    }

    fn priced(
        broker: Arc<dyn ExecutionBroker>,
        in_session: fn(&InstrumentKey, chrono::DateTime<chrono::Utc>) -> bool,
    ) -> (Oms, Arc<prism_feed::FeedBus>) {
        let bus = Arc::new(prism_feed::FeedBus::new(16));
        let prices = prism_feed::OrderPrices::new(bus.clone(), in_session);
        let oms = Oms::new(broker, RiskLimits::default()).with_prices(Arc::new(prices));
        (oms, bus)
    }

    #[tokio::test]
    async fn a_market_order_is_valued_at_a_recent_price_and_refused_with_a_stale_one() {
        let (oms, bus) = priced(Resting::new("sandbox"), |_, _| true);
        assert!(matches!(
            oms.submit(&market_buy(10), None).await,
            Err(OmsError::Risk(RiskError::NoPrice))
        ));
        tick_infy(&bus, dec!(1500), 5);
        // 10 x 1500 is under the ₹2,00,000 limit; 200 x 1500 is over it.
        assert!(oms.submit(&market_buy(10), None).await.is_ok());
        assert!(matches!(
            oms.submit(&market_buy(200), None).await,
            Err(OmsError::Risk(RiskError::OrderValue { .. }))
        ));
        tick_infy(&bus, dec!(1500), 61);
        assert!(matches!(
            oms.submit(&market_buy(10), None).await,
            Err(OmsError::Risk(RiskError::NoPrice))
        ));
    }

    #[tokio::test]
    async fn outside_a_session_the_last_price_counts_at_any_age() {
        let (oms, bus) = priced(Resting::new("sandbox"), |_, _| false);
        tick_infy(&bus, dec!(1500), 6 * 3600);
        assert!(oms.submit(&market_buy(10), None).await.is_ok());
    }

    #[tokio::test]
    async fn an_slm_order_needs_a_last_price_not_its_trigger() {
        // No feed at all: refused even with a trigger price.
        let oms = Oms::new(Resting::new("sandbox"), RiskLimits::default());
        assert!(matches!(
            oms.submit(&slm_buy(10, dec!(1500)), None).await,
            Err(OmsError::Risk(RiskError::NoPrice))
        ));
        let (oms, bus) = priced(Resting::new("sandbox"), |_, _| true);
        tick_infy(&bus, dec!(1500), 1);
        assert!(oms.submit(&slm_buy(10, dec!(1490)), None).await.is_ok());
        // Valued at the last price (200 x 1500), not the trigger (200 x 900).
        assert!(matches!(
            oms.submit(&slm_buy(200, dec!(900)), None).await,
            Err(OmsError::Risk(RiskError::OrderValue { .. }))
        ));
    }

    #[tokio::test]
    async fn a_modified_slm_order_is_valued_at_the_last_price_too() {
        let broker = Resting::new("sandbox");
        let (oms, bus) = priced(broker.clone(), |_, _| true);
        tick_infy(&bus, dec!(1500), 1);
        let (_, id) = accepted(oms.submit(&slm_buy(10, dec!(1490)), None).await.unwrap());
        let more = OrderModify {
            quantity: Some(20),
            ..OrderModify::default()
        };
        assert!(oms.modify("sandbox", &id, &more).await.is_ok());
        tick_infy(&bus, dec!(1500), 61);
        assert!(matches!(
            oms.modify("sandbox", &id, &more).await,
            Err(OmsError::Risk(RiskError::NoPrice))
        ));
    }

    #[tokio::test]
    async fn new_limits_apply_to_the_next_order() {
        let oms = Oms::new(Resting::new("sandbox"), RiskLimits::default());
        oms.submit(&limit_buy(10, dec!(100)), None).await.unwrap();
        oms.set_limits(RiskLimits {
            max_quantity: 5,
            ..RiskLimits::default()
        });
        let refused = oms.submit(&limit_buy(10, dec!(100)), None).await;
        assert!(matches!(
            refused,
            Err(OmsError::Risk(RiskError::Quantity { qty: 10, max: 5 }))
        ));
    }

    #[tokio::test]
    async fn modify_keeps_the_id_and_rechecks_limits() {
        let broker = Resting::new("sandbox");
        let oms = Oms::new(broker.clone(), RiskLimits::default());
        let placed = oms.submit(&limit_buy(10, dec!(100)), None).await;
        let (_, id) = accepted(placed.unwrap());

        let change = OrderModify {
            price: Some(dec!(101)),
            ..OrderModify::default()
        };
        let order = oms.modify("sandbox", &id, &change).await.unwrap();
        assert_eq!(order.broker_order_id, id);
        assert_eq!(order.request.price, Some(dec!(101)));
        assert_eq!(broker.modified.lock().unwrap()[0].price, Some(dec!(101)));

        let too_big = OrderModify {
            quantity: Some(10_000),
            ..OrderModify::default()
        };
        assert!(matches!(
            oms.modify("sandbox", &id, &too_big).await,
            Err(OmsError::Risk(_))
        ));
        assert_eq!(broker.modified.lock().unwrap().len(), 1);

        oms.halt();
        assert!(matches!(
            oms.modify("sandbox", &id, &change).await,
            Err(OmsError::Halted)
        ));
        // Cancels still go through, so you can always reduce risk.
        oms.cancel("sandbox", &id).await.unwrap();
        assert_eq!(broker.cancelled.lock().unwrap()[..], [id.clone()][..]);
        assert!(matches!(
            oms.cancel("sandbox", &id).await,
            Err(OmsError::NotOpen(OrderStatus::Cancelled))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn a_modify_is_not_sent_once_the_kill_switch_is_on() {
        let broker = Resting::new("sandbox");
        let oms = Oms::new(broker.clone(), RiskLimits::default());
        let id = broker.add_outside_order(limit_buy(3, dec!(50)));
        *broker.reads.lock().unwrap() = Reads::Slow(Duration::from_secs(1));
        let change = OrderModify {
            price: Some(dec!(51)),
            ..OrderModify::default()
        };
        // Turned on while the order book is being read.
        let (modified, ()) = tokio::join!(oms.modify("sandbox", &id, &change), async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            oms.halt();
        });
        assert!(matches!(modified, Err(OmsError::Halted)));
        assert!(broker.modified.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_outside_order_can_be_modified_and_cancelled() {
        let broker = Resting::new("sandbox");
        let oms = Oms::new(broker.clone(), RiskLimits::default());
        let theirs = broker.add_outside_order(limit_buy(3, dec!(50)));
        let change = OrderModify {
            price: Some(dec!(51)),
            ..OrderModify::default()
        };
        oms.modify("sandbox", &theirs, &change).await.unwrap();
        oms.cancel("sandbox", &theirs).await.unwrap();
        assert!(matches!(
            oms.cancel("sandbox", &BrokerOrderId("nope".into())).await,
            Err(OmsError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn requests_for_another_broker_never_reach_it() {
        let old = Resting::new("sandbox");
        let oms = Oms::new(old.clone(), RiskLimits::default());
        let placed = oms.submit(&limit_buy(1, dec!(10)), None).await;
        let (_, id) = accepted(placed.unwrap());
        oms.set_route(paper());

        let change = OrderModify {
            price: Some(dec!(11)),
            ..OrderModify::default()
        };
        let err = oms.modify("sandbox", &id, &change).await.unwrap_err();
        assert!(matches!(
            &err,
            OmsError::NotActive {
                active: "paper",
                ..
            }
        ));
        assert!(err.to_string().contains("switch to it first"));
        assert!(matches!(
            oms.cancel("sandbox", &id).await,
            Err(OmsError::NotActive { .. })
        ));
        assert!(old.modified.lock().unwrap().is_empty());
        assert!(old.cancelled.lock().unwrap().is_empty());
        // Only the new broker's book is shown.
        assert!(oms.orders().await.unwrap().rows.is_empty());
    }

    #[tokio::test]
    async fn updates_come_only_from_the_route() {
        let old = Resting::new("sandbox");
        let oms = Oms::new(old.clone(), RiskLimits::default());
        oms.set_route(paper());
        let (broker, mut rx) = oms.order_updates();
        assert_eq!(broker, "paper");
        let _ = old.updates.send(OrderUpdate {
            broker_order_id: BrokerOrderId("sandbox-1".into()),
            tag: None,
            status: OrderStatus::Complete,
            filled_quantity: 1,
            average_price: Some(dec!(10)),
            reason: None,
            time: chrono::Utc::now(),
        });
        assert!(
            rx.try_recv().is_err(),
            "the old broker's update never arrives"
        );
        let placed = oms.submit(&limit_buy(1, dec!(10)), None).await;
        accepted(placed.unwrap());
        assert!(
            rx.try_recv()
                .unwrap()
                .broker_order_id
                .0
                .starts_with("paper-")
        );
    }

    #[tokio::test]
    async fn a_cancel_goes_through_when_the_book_cannot_be_read() {
        let broker = Resting::new("sandbox");
        let oms = Oms::new(broker.clone(), RiskLimits::default());
        let id = broker.add_outside_order(limit_buy(1, dec!(10)));
        *broker.reads.lock().unwrap() = Reads::Fail;
        oms.cancel("sandbox", &id).await.unwrap();
        assert_eq!(broker.cancelled.lock().unwrap().len(), 1);
        // A modify needs the order as it stands, so it waits for the book.
        let change = OrderModify {
            price: Some(dec!(11)),
            ..OrderModify::default()
        };
        assert!(matches!(
            oms.modify("sandbox", &id, &change).await,
            Err(OmsError::Broker(BrokerError::RateLimited))
        ));
    }

    #[tokio::test]
    async fn a_stalled_broker_read_times_out() {
        let broker = Resting::new("sandbox");
        let mut oms = Oms::new(broker.clone(), RiskLimits::default());
        oms.read_deadline = Duration::from_millis(20);
        *broker.reads.lock().unwrap() = Reads::Stall;
        for err in [
            oms.orders().await.unwrap_err(),
            oms.positions().await.unwrap_err(),
            oms.open_orders().await.unwrap_err(),
        ] {
            assert!(
                matches!(&err, OmsError::Broker(BrokerError::Network(m)) if m.contains("no answer")),
                "{err}"
            );
        }
        // And a cancel still reaches the broker.
        let id = BrokerOrderId("sandbox-9".into());
        oms.cancel("sandbox", &id).await.unwrap();
        assert_eq!(broker.cancelled.lock().unwrap()[..], [id][..]);
    }

    #[tokio::test]
    async fn open_orders_counts_what_may_still_change() {
        let broker = Resting::new("sandbox");
        let oms = Oms::new(broker.clone(), RiskLimits::default());
        let a = broker.add_outside_order(limit_buy(1, dec!(10)));
        broker.add_outside_order(limit_buy(1, dec!(10)));
        assert_eq!(oms.open_orders().await.unwrap(), 2);
        broker.set_status(&a, OrderStatus::Complete);
        assert_eq!(oms.open_orders().await.unwrap(), 1);
    }

    #[tokio::test]
    async fn the_route_change_is_seen() {
        let (first, other) = (Resting::new("first"), Resting::new("other"));
        let oms = Oms::new(first.clone(), RiskLimits::default());
        let mut routes = oms.route_changes();
        let mut raised = || {
            let raised = routes.has_changed().unwrap();
            routes.mark_unchanged();
            raised
        };
        oms.set_route(first.clone());
        assert!(!raised(), "the same broker");
        oms.set_route(other.clone());
        assert!(raised());
        let infy = limit_buy(1, dec!(1)).instrument;
        let replay = |broker: &Arc<Resting>| ReplayRoute {
            broker: broker.clone(),
            prices: Arc::new(NoPrices),
            instrument: infy.clone(),
        };
        oms.set_replay(Some(replay(&Resting::new("replay"))));
        assert!(raised());
        oms.set_route(first.clone());
        assert!(!raised(), "hidden behind the replay");
        oms.set_replay(Some(replay(&Resting::new("replay"))));
        assert!(raised(), "another replay has another book");
        oms.set_replay(None);
        assert!(raised());
        oms.set_replay(None);
        assert!(!raised());
    }

    #[tokio::test]
    async fn revalue_changes_only_prices_and_pnl() {
        struct Now(std::sync::Mutex<Option<Decimal>>);
        impl LastPrice for Now {
            fn last_price(&self, _: &InstrumentKey) -> Option<Decimal> {
                *self.0.lock().unwrap()
            }
        }
        let broker = Resting::new("first");
        *broker.held.lock().unwrap() = vec![Position {
            instrument: limit_buy(1, dec!(1)).instrument,
            product: prism_core::Product::Mis,
            net_quantity: 10,
            average_price: dec!(100),
            last_price: Some(dec!(101)),
            realized_pnl: dec!(5),
        }];
        let prices = Arc::new(Now(None.into()));
        let oms = Oms::new(broker.clone(), RiskLimits::default()).with_prices(prices.clone());
        let read = oms.positions().await.unwrap();
        assert_eq!(read.total.pnl, dec!(15));
        assert_eq!(oms.revalue(&read), Some(read.clone()), "no newer price");

        *prices.0.lock().unwrap() = Some(dec!(103));
        // The broker is not asked again.
        *broker.reads.lock().unwrap() = Reads::Fail;
        let now = oms.revalue(&read).unwrap();
        assert_eq!((now.total.pnl, now.rows[0].pnl), (dec!(35), Some(dec!(35))));
        assert_eq!(now.rows[0].position.last_price, Some(dec!(103)));
        assert_eq!(now.rows[0].position.net_quantity, 10);

        oms.set_route(Resting::new("other"));
        assert_eq!(oms.revalue(&read), None);
    }

    #[tokio::test]
    async fn an_older_resume_leaves_a_newer_halt() {
        let oms = Oms::new(Resting::new("first"), RiskLimits::default());
        oms.halt();
        let seen = oms.kill_switch().halts;
        // Turned on again, whether or not it was off in between.
        oms.halt();
        assert!(!oms.resume_after(seen));
        assert!(oms.is_halted());
        assert!(oms.resume_after(oms.kill_switch().halts));
        assert!(!oms.is_halted());
        assert!(oms.resume_after(seen), "nothing to protect");
    }

    #[tokio::test]
    async fn the_kill_switch_and_limits_raise_events() {
        let limits = RiskLimits {
            max_quantity: 10,
            ..RiskLimits::default()
        };
        let oms = Oms::new(Resting::new("first"), limits);
        let mut events = oms.risk_events();
        let mut raised = || std::iter::from_fn(|| events.try_recv().ok()).collect::<Vec<_>>();
        let kill = |halted, halts| RiskEvent::KillSwitch(KillSwitch { halted, halts });
        oms.halt();
        assert_eq!(raised(), [kill(true, 1)]);
        oms.halt();
        assert_eq!(raised(), []);
        oms.resume();
        oms.halt();
        assert_eq!(raised(), [kill(false, 2), kill(true, 3)]);
        oms.resume();
        oms.resume();
        assert_eq!(raised(), [kill(false, 3)]);

        let over = |qty: u32, message: String| RiskEvent::Limit {
            exceeded: Exceeded {
                limit: "max_quantity",
                value: qty.into(),
                cap: dec!(10),
            },
            instrument: limit_buy(1, dec!(1)).instrument,
            message,
        };
        let refused = oms.submit(&limit_buy(11, dec!(100)), None).await;
        let message = refused.unwrap_err().to_string();
        assert_eq!(raised(), [over(11, message)]);

        let placed = oms.submit(&limit_buy(5, dec!(100)), None).await;
        let (broker, id) = accepted(placed.unwrap());
        let more = OrderModify {
            quantity: Some(12),
            ..OrderModify::default()
        };
        let refused = oms.modify(broker, &id, &more).await;
        let message = refused.unwrap_err().to_string();
        assert_eq!(raised(), [over(12, message)]);

        // Refused, but by no limit.
        let market = OrderRequest {
            order_type: OrderType::Market,
            price: None,
            ..limit_buy(1, dec!(1))
        };
        assert!(matches!(
            oms.submit(&market, None).await,
            Err(OmsError::Risk(RiskError::NoPrice))
        ));
        assert_eq!(raised(), []);
    }
}
