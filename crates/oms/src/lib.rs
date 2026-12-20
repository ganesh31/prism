//! Every order goes through the OMS: risk checks first, then the broker.
//!
//! The OMS owns the order id (docs/adr/0001): it gives each order a
//! [`ClientOrderId`] before calling the broker and keeps one order book
//! keyed by it, whichever broker the order went to.

mod paper;
mod picker;
mod risk;

pub use paper::{PAPER_ID, PaperBroker, PaperPlugin};
pub use picker::{Picker, PickerError, PickerSettings, Slot, Switch};
pub use risk::{RiskError, RiskLimits};

use chrono::Utc;
use prism_broker::{BrokerError, ExecutionBroker};
use prism_core::{
    BrokerOrderId, ClientOrderId, Order, OrderModify, OrderRequest, OrderStatus, OrderUpdate,
    Position,
};
use rust_decimal::Decimal;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use tokio::sync::broadcast::{self, error::TryRecvError};

#[derive(Debug, thiserror::Error)]
pub enum OmsError {
    #[error("kill switch is on: no new orders")]
    Halted,
    #[error(transparent)]
    Risk(#[from] RiskError),
    #[error(transparent)]
    Broker(#[from] BrokerError),
    #[error("no order with id {0}")]
    NotFound(ClientOrderId),
    #[error("order is {0:?}, not open")]
    NotOpen(OrderStatus),
    #[error("order went to broker {0:?}, which the engine no longer has")]
    BrokerGone(String),
    #[error("a different broker already uses the id {0:?}")]
    BrokerConflict(&'static str),
}

/// A position and the broker that holds it.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct BrokerPosition {
    pub broker_id: &'static str,
    #[serde(flatten)]
    pub position: Position,
}

/// Positions at every broker the OMS has sent orders to, so a position
/// stays visible after the order broker changes.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct PositionBook {
    pub positions: Vec<BrokerPosition>,
    /// Brokers whose positions could not be read, with the reason.
    pub unavailable: Vec<(&'static str, String)>,
}

/// How long one broker gets to report its positions.
pub const POSITIONS_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);

pub struct Oms {
    /// Where new orders go: the picker's order slot. Swappable at runtime.
    route: RwLock<Arc<dyn ExecutionBroker>>,
    /// Every broker that has held the route, by id, so orders placed before
    /// a switch are still modified and cancelled at the broker that has them.
    brokers: Mutex<HashMap<&'static str, Arc<dyn ExecutionBroker>>>,
    limits: RiskLimits,
    halted: AtomicBool,
    /// In memory until orders are stored in SQLite (P-13). UUIDv7 keys keep
    /// it in creation order.
    book: Mutex<BTreeMap<ClientOrderId, Order>>,
    /// One update stream per broker in `brokers`.
    updates: Mutex<Vec<broadcast::Receiver<OrderUpdate>>>,
}

impl Oms {
    pub fn new(broker: Arc<dyn ExecutionBroker>, limits: RiskLimits) -> Self {
        let oms = Self {
            route: RwLock::new(broker.clone()),
            brokers: Mutex::default(),
            limits,
            halted: AtomicBool::new(false),
            book: Mutex::default(),
            updates: Mutex::default(),
        };
        oms.remember(broker)
            .expect("an empty OMS has no broker to conflict with");
        oms
    }

    /// The broker new orders go to.
    pub fn broker(&self) -> Arc<dyn ExecutionBroker> {
        self.route
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Sends new orders to `broker` from now on, without a restart. Orders
    /// already at the previous broker stay there and stay in the book.
    /// Returns the previous broker's id. A different broker object that
    /// reuses a known id is refused: orders already placed would otherwise
    /// be modified and cancelled at the wrong object.
    pub fn set_broker(&self, broker: Arc<dyn ExecutionBroker>) -> Result<&'static str, OmsError> {
        self.drain_updates();
        self.remember(broker.clone())?;
        let mut route = self.route.write().unwrap_or_else(PoisonError::into_inner);
        let previous = route.id();
        *route = broker;
        if previous != route.id() {
            tracing::info!(from = previous, to = route.id(), "order broker switched");
        }
        Ok(previous)
    }

    /// Positions at every broker the OMS has used, by broker id. Each
    /// broker gets [`POSITIONS_DEADLINE`]; one that misses it is listed as
    /// unavailable so a stalled broker can't hold up the others.
    pub async fn positions(&self) -> PositionBook {
        self.positions_within(POSITIONS_DEADLINE).await
    }

    async fn positions_within(&self, deadline: std::time::Duration) -> PositionBook {
        let mut brokers: Vec<_> = self
            .brokers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        brokers.sort_by_key(|b| b.id());
        let mut book = PositionBook::default();
        for broker in brokers {
            match tokio::time::timeout(deadline, broker.positions()).await {
                Err(_) => book
                    .unavailable
                    .push((broker.id(), format!("no answer within {deadline:?}"))),
                Ok(Err(e)) => book.unavailable.push((broker.id(), e.to_string())),
                Ok(Ok(list)) => {
                    book.positions
                        .extend(list.into_iter().map(|position| BrokerPosition {
                            broker_id: broker.id(),
                            position,
                        }))
                }
            }
        }
        book
    }

    /// Orders at `broker_id` that may still change: pending, open or
    /// unknown. The app warns before switching away while there are any.
    pub fn live_orders_at(&self, broker_id: &str) -> usize {
        self.orders()
            .iter()
            .filter(|o| o.broker_id == broker_id && !o.status.is_final())
            .count()
    }

    /// Whether `set_broker(broker)` would be accepted, without changing
    /// anything.
    pub fn check_route(&self, broker: &Arc<dyn ExecutionBroker>) -> Result<(), OmsError> {
        let brokers = self.brokers.lock().unwrap_or_else(PoisonError::into_inner);
        match brokers.get(broker.id()) {
            Some(known) if !Arc::ptr_eq(known, broker) => {
                Err(OmsError::BrokerConflict(broker.id()))
            }
            _ => Ok(()),
        }
    }

    fn remember(&self, broker: Arc<dyn ExecutionBroker>) -> Result<(), OmsError> {
        let mut brokers = self.brokers.lock().unwrap_or_else(PoisonError::into_inner);
        match brokers.get(broker.id()) {
            Some(known) if Arc::ptr_eq(known, &broker) => Ok(()),
            Some(_) => Err(OmsError::BrokerConflict(broker.id())),
            None => {
                self.updates
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(broker.order_updates());
                brokers.insert(broker.id(), broker);
                Ok(())
            }
        }
    }

    fn broker_for(&self, order: &Order) -> Result<Arc<dyn ExecutionBroker>, OmsError> {
        self.brokers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(order.broker_id.as_str())
            .cloned()
            .ok_or_else(|| OmsError::BrokerGone(order.broker_id.clone()))
    }

    /// Places an order. A `client_order_id` already in the book returns
    /// that order instead of placing another; with none, the OMS makes one.
    /// `last_price` values MARKET orders for the order-value limit.
    pub async fn submit(
        &self,
        req: &OrderRequest,
        client_order_id: Option<ClientOrderId>,
        last_price: Option<Decimal>,
    ) -> Result<Order, OmsError> {
        self.drain_updates();
        // Taken once, so a switch mid-call cannot split the order.
        let broker = self.broker();
        let id = client_order_id.unwrap_or_default();
        {
            let mut book = self.lock_book();
            if let Some(existing) = book.get(&id) {
                return Ok(existing.clone());
            }
            if self.is_halted() {
                return Err(OmsError::Halted);
            }
            self.limits.check(req, last_price)?;
            // Recorded before the broker call, so a repeat sent meanwhile
            // finds it instead of placing a second order.
            book.insert(
                id,
                Order {
                    client_order_id: id,
                    broker_id: broker.id().to_owned(),
                    broker_order_id: None,
                    request: req.clone(),
                    status: OrderStatus::Pending,
                    filled_quantity: 0,
                    average_price: None,
                    reason: None,
                    updated_at: Utc::now(),
                },
            );
        }

        let result = broker.place_order(&id, req).await;
        let order = {
            let mut book = self.lock_book();
            let order = book.get_mut(&id).expect("pending order stays in the book");
            order.updated_at = Utc::now();
            match &result {
                Ok(broker_order_id) => {
                    order.broker_order_id = Some(broker_order_id.clone());
                    if order.status == OrderStatus::Pending {
                        order.status = OrderStatus::Open;
                    }
                    tracing::info!(broker = %order.broker_id, order = %id, instrument = %req.instrument, "order placed");
                }
                Err(e) => {
                    // After a network or decode error the broker may still
                    // have the order, so it is not marked rejected.
                    order.status = match e {
                        BrokerError::Network(_) | BrokerError::Decode(_) => OrderStatus::Unknown,
                        _ => OrderStatus::Rejected,
                    };
                    order.reason = Some(e.to_string());
                }
            }
            order.clone()
        };
        result?;
        self.drain_updates();
        Ok(self.order(&id).unwrap_or(order))
    }

    /// Changes an open order's price, trigger price or quantity. The order
    /// keeps its id, and the changed order passes the risk limits again.
    pub async fn modify(
        &self,
        id: &ClientOrderId,
        change: &OrderModify,
    ) -> Result<Order, OmsError> {
        let (order, broker_order_id) = self.open_order(id)?;
        let updated = change.apply_to(&order.request);
        self.limits.check(&updated, None)?;
        self.broker_for(&order)?
            .modify_order(&broker_order_id, &updated)
            .await?;
        let mut book = self.lock_book();
        let order = book.get_mut(id).ok_or(OmsError::NotFound(*id))?;
        order.request = updated;
        order.updated_at = Utc::now();
        Ok(order.clone())
    }

    /// Asks the broker to cancel an open order. The order turns
    /// `Cancelled` when the broker's update says so.
    pub async fn cancel(&self, id: &ClientOrderId) -> Result<Order, OmsError> {
        let (order, broker_order_id) = self.open_order(id)?;
        self.broker_for(&order)?
            .cancel_order(&broker_order_id)
            .await?;
        self.drain_updates();
        self.order(id).ok_or(OmsError::NotFound(*id))
    }

    pub fn order(&self, id: &ClientOrderId) -> Option<Order> {
        self.drain_updates();
        self.lock_book().get(id).cloned()
    }

    /// Every order, oldest first.
    pub fn orders(&self) -> Vec<Order> {
        self.drain_updates();
        self.lock_book().values().cloned().collect()
    }

    /// Stops new orders. Open orders and positions are left to the trader.
    pub fn halt(&self) {
        self.halted.store(true, Ordering::SeqCst);
        tracing::warn!("kill switch engaged");
    }

    pub fn resume(&self) {
        self.halted.store(false, Ordering::SeqCst);
    }

    pub fn is_halted(&self) -> bool {
        self.halted.load(Ordering::SeqCst)
    }

    /// An open order and the broker's id for it.
    fn open_order(&self, id: &ClientOrderId) -> Result<(Order, BrokerOrderId), OmsError> {
        let order = self.order(id).ok_or(OmsError::NotFound(*id))?;
        match (&order.status, &order.broker_order_id) {
            (OrderStatus::Open, Some(broker_id)) => {
                let broker_id = broker_id.clone();
                Ok((order, broker_id))
            }
            // Open by an update but not yet acknowledged: wait for the ack.
            (OrderStatus::Open, None) => Err(OmsError::NotOpen(OrderStatus::Pending)),
            (status, _) => Err(OmsError::NotOpen(*status)),
        }
    }

    /// Applies every order update the broker has sent since the last call.
    fn drain_updates(&self) {
        let mut streams = self.updates.lock().unwrap_or_else(PoisonError::into_inner);
        for rx in streams.iter_mut() {
            loop {
                match rx.try_recv() {
                    Ok(update) => self.apply(update),
                    Err(TryRecvError::Lagged(n)) => {
                        tracing::warn!(missed = n, "order updates lagged; statuses may be stale")
                    }
                    Err(TryRecvError::Empty | TryRecvError::Closed) => break,
                }
            }
        }
    }

    fn apply(&self, u: OrderUpdate) {
        let mut book = self.lock_book();
        let Some(order) = book.get_mut(&u.client_order_id) else {
            tracing::debug!(order = %u.client_order_id, "update for an order not in the book");
            return;
        };
        if order.status.is_final() {
            return;
        }
        if order.broker_order_id.is_none() {
            order.broker_order_id = u.broker_order_id;
        }
        order.status = u.status;
        order.filled_quantity = u.filled_quantity;
        order.average_price = u.average_price.or(order.average_price);
        if u.reason.is_some() {
            order.reason = u.reason;
        }
        order.updated_at = u.time;
    }

    fn lock_book(&self) -> std::sync::MutexGuard<'_, BTreeMap<ClientOrderId, Order>> {
        self.book.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use prism_broker::BrokerResult;
    use prism_core::*;
    use rust_decimal_macros::dec;

    fn limit_buy(qty: u32, price: Decimal) -> OrderRequest {
        OrderRequest {
            instrument: InstrumentKey::new(Exchange::Nse, "INFY"),
            side: Side::Buy,
            quantity: qty,
            order_type: OrderType::Limit,
            product: Product::Mis,
            price: Some(price),
            trigger_price: None,
            validity: Validity::Day,
            tag: None,
        }
    }

    fn paper_oms() -> Oms {
        Oms::new(Arc::new(PaperBroker::default()), RiskLimits::default())
    }

    #[tokio::test]
    async fn paper_fill_then_kill_switch() {
        let oms = paper_oms();
        let order = oms
            .submit(&limit_buy(10, dec!(1500)), None, None)
            .await
            .unwrap();
        assert_eq!(order.status, OrderStatus::Complete);
        assert_eq!(order.filled_quantity, 10);
        assert_eq!(order.broker_id, "paper");
        assert!(order.broker_order_id.is_some());
        let pos = oms.broker().positions().await.unwrap();
        assert_eq!(pos[0].net_quantity, 10);
        assert_eq!(pos[0].average_price, dec!(1500));

        oms.halt();
        assert!(matches!(
            oms.submit(&limit_buy(1, dec!(1500)), None, None).await,
            Err(OmsError::Halted)
        ));
    }

    #[tokio::test]
    async fn engine_makes_a_uuidv7_id() {
        let oms = paper_oms();
        let order = oms
            .submit(&limit_buy(1, dec!(10)), None, None)
            .await
            .unwrap();
        assert_eq!(order.client_order_id.0.get_version_num(), 7);
        assert_eq!(oms.orders().len(), 1);
    }

    #[tokio::test]
    async fn repeated_client_order_id_returns_the_same_order() {
        let oms = paper_oms();
        let id = ClientOrderId::new();
        let first = oms
            .submit(&limit_buy(10, dec!(100)), Some(id), None)
            .await
            .unwrap();
        let again = oms
            .submit(&limit_buy(10, dec!(100)), Some(id), None)
            .await
            .unwrap();
        assert_eq!(first.client_order_id, id);
        assert_eq!(again, first);
        assert_eq!(oms.orders().len(), 1);
        // The paper broker filled it once.
        assert_eq!(oms.broker().positions().await.unwrap()[0].net_quantity, 10);
    }

    #[tokio::test]
    async fn repeat_still_returns_the_order_after_the_kill_switch() {
        let oms = paper_oms();
        let id = ClientOrderId::new();
        oms.submit(&limit_buy(1, dec!(100)), Some(id), None)
            .await
            .unwrap();
        oms.halt();
        let again = oms.submit(&limit_buy(1, dec!(100)), Some(id), None).await;
        assert_eq!(again.unwrap().client_order_id, id);
    }

    #[tokio::test]
    async fn order_value_limit_blocks_fat_finger() {
        let limits = RiskLimits {
            max_order_value: dec!(100000),
            ..RiskLimits::default()
        };
        let oms = Oms::new(Arc::new(PaperBroker::default()), limits);
        let err = oms
            .submit(&limit_buy(1000, dec!(1500)), None, None)
            .await
            .unwrap_err();
        assert!(matches!(err, OmsError::Risk(RiskError::OrderValue { .. })));
        assert!(oms.orders().is_empty());
    }

    #[tokio::test]
    async fn modify_on_a_filled_paper_order_is_refused() {
        let oms = paper_oms();
        let order = oms
            .submit(&limit_buy(1, dec!(10)), None, None)
            .await
            .unwrap();
        let change = OrderModify {
            price: Some(dec!(11)),
            ..OrderModify::default()
        };
        let err = oms
            .modify(&order.client_order_id, &change)
            .await
            .unwrap_err();
        assert!(matches!(err, OmsError::NotOpen(OrderStatus::Complete)));
        let missing = oms
            .modify(&ClientOrderId::new(), &change)
            .await
            .unwrap_err();
        assert!(matches!(missing, OmsError::NotFound(_)));
    }

    /// A broker that leaves orders open, to test modify and cancel.
    #[derive(Default)]
    struct Resting {
        modified: Mutex<Vec<(BrokerOrderId, OrderRequest)>>,
        updates: Option<broadcast::Sender<OrderUpdate>>,
        fail_with_network: bool,
    }

    #[async_trait]
    impl ExecutionBroker for Resting {
        fn id(&self) -> &'static str {
            "resting"
        }
        async fn place_order(
            &self,
            id: &ClientOrderId,
            _req: &OrderRequest,
        ) -> BrokerResult<BrokerOrderId> {
            if self.fail_with_network {
                return Err(BrokerError::Network("timed out".into()));
            }
            Ok(BrokerOrderId(format!("r-{id}")))
        }
        async fn modify_order(
            &self,
            id: &BrokerOrderId,
            updated: &OrderRequest,
        ) -> BrokerResult<()> {
            self.modified
                .lock()
                .unwrap()
                .push((id.clone(), updated.clone()));
            Ok(())
        }
        async fn cancel_order(&self, _id: &BrokerOrderId) -> BrokerResult<()> {
            Ok(())
        }
        async fn orders(&self) -> BrokerResult<Vec<BrokerOrder>> {
            Ok(vec![])
        }
        async fn positions(&self) -> BrokerResult<Vec<Position>> {
            Ok(vec![])
        }
        fn order_updates(&self) -> broadcast::Receiver<OrderUpdate> {
            match &self.updates {
                Some(tx) => tx.subscribe(),
                None => broadcast::channel(1).1,
            }
        }
    }

    #[tokio::test]
    async fn modify_keeps_the_id_and_rechecks_limits() {
        let broker = Arc::new(Resting::default());
        let oms = Oms::new(broker.clone(), RiskLimits::default());
        let order = oms
            .submit(&limit_buy(10, dec!(100)), None, None)
            .await
            .unwrap();
        assert_eq!(order.status, OrderStatus::Open);

        let change = OrderModify {
            price: Some(dec!(101)),
            quantity: Some(20),
            ..OrderModify::default()
        };
        let modified = oms.modify(&order.client_order_id, &change).await.unwrap();
        assert_eq!(modified.client_order_id, order.client_order_id);
        assert_eq!(modified.broker_order_id, order.broker_order_id);
        assert_eq!(modified.request.price, Some(dec!(101)));
        assert_eq!(modified.request.quantity, 20);
        let sent = broker.modified.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        assert_eq!(Some(sent[0].0.clone()), order.broker_order_id);

        let too_big = OrderModify {
            quantity: Some(1_000_000),
            ..OrderModify::default()
        };
        let err = oms
            .modify(&order.client_order_id, &too_big)
            .await
            .unwrap_err();
        assert!(matches!(err, OmsError::Risk(RiskError::Quantity { .. })));
        assert_eq!(
            oms.order(&order.client_order_id).unwrap().request.quantity,
            20
        );
    }

    #[tokio::test]
    async fn updates_move_an_order_through_its_lifecycle() {
        let tx = broadcast::channel(16).0;
        let broker = Arc::new(Resting {
            updates: Some(tx.clone()),
            ..Resting::default()
        });
        let oms = Oms::new(broker, RiskLimits::default());
        let order = oms
            .submit(&limit_buy(10, dec!(100)), None, None)
            .await
            .unwrap();
        let update = |status, filled| OrderUpdate {
            client_order_id: order.client_order_id,
            broker_order_id: order.broker_order_id.clone(),
            status,
            filled_quantity: filled,
            average_price: Some(dec!(100)),
            reason: None,
            time: Utc::now(),
        };

        oms.cancel(&order.client_order_id).await.unwrap();
        tx.send(update(OrderStatus::Cancelled, 0)).unwrap();
        assert_eq!(
            oms.order(&order.client_order_id).unwrap().status,
            OrderStatus::Cancelled
        );

        // A final order never changes again.
        tx.send(update(OrderStatus::Complete, 10)).unwrap();
        let after = oms.order(&order.client_order_id).unwrap();
        assert_eq!(after.status, OrderStatus::Cancelled);
        assert_eq!(after.filled_quantity, 0);
    }

    #[tokio::test]
    async fn a_second_broker_object_with_a_known_id_is_refused() {
        let first = Arc::new(PaperBroker::default());
        let oms = Oms::new(first.clone(), RiskLimits::default());
        let impostor = Arc::new(PaperBroker::default());
        assert!(matches!(
            oms.set_broker(impostor),
            Err(OmsError::BrokerConflict("paper"))
        ));
        // The same object again is fine and changes nothing.
        assert_eq!(oms.set_broker(first.clone()).unwrap(), "paper");
        let order = oms
            .submit(&limit_buy(1, dec!(10)), None, None)
            .await
            .unwrap();
        assert_eq!(order.status, OrderStatus::Complete);
        assert_eq!(first.orders().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn positions_stay_visible_after_a_switch() {
        let oms = paper_oms();
        oms.submit(&limit_buy(10, dec!(100)), None, None)
            .await
            .unwrap();
        oms.set_broker(Arc::new(Resting::default())).unwrap();
        let book = oms.positions().await;
        assert_eq!(book.positions.len(), 1);
        assert_eq!(book.positions[0].broker_id, "paper");
        assert_eq!(book.positions[0].position.net_quantity, 10);
        assert!(book.unavailable.is_empty());
        let json = serde_json::to_value(&book.positions[0]).unwrap();
        assert_eq!(json["broker_id"], "paper");
        assert_eq!(json["net_quantity"], 10);
    }

    /// A broker whose positions call never answers.
    struct Stalled;

    #[async_trait]
    impl ExecutionBroker for Stalled {
        fn id(&self) -> &'static str {
            "stalled"
        }
        async fn place_order(
            &self,
            _: &ClientOrderId,
            _: &OrderRequest,
        ) -> BrokerResult<BrokerOrderId> {
            Err(BrokerError::Rejected("unused".into()))
        }
        async fn modify_order(&self, _: &BrokerOrderId, _: &OrderRequest) -> BrokerResult<()> {
            Ok(())
        }
        async fn cancel_order(&self, _: &BrokerOrderId) -> BrokerResult<()> {
            Ok(())
        }
        async fn orders(&self) -> BrokerResult<Vec<BrokerOrder>> {
            Ok(vec![])
        }
        async fn positions(&self) -> BrokerResult<Vec<Position>> {
            std::future::pending().await
        }
        fn order_updates(&self) -> broadcast::Receiver<OrderUpdate> {
            broadcast::channel(1).1
        }
    }

    #[tokio::test]
    async fn a_stalled_broker_does_not_hold_up_positions() {
        let oms = paper_oms();
        oms.submit(&limit_buy(10, dec!(100)), None, None)
            .await
            .unwrap();
        oms.set_broker(Arc::new(Stalled)).unwrap();
        let book = oms
            .positions_within(std::time::Duration::from_millis(50))
            .await;
        assert_eq!(book.positions.len(), 1);
        assert_eq!(book.positions[0].broker_id, "paper");
        assert_eq!(book.unavailable.len(), 1);
        assert_eq!(book.unavailable[0].0, "stalled");
    }

    #[tokio::test]
    async fn network_error_leaves_the_order_unknown_not_rejected() {
        let broker = Arc::new(Resting {
            fail_with_network: true,
            ..Resting::default()
        });
        let oms = Oms::new(broker, RiskLimits::default());
        let id = ClientOrderId::new();
        let err = oms.submit(&limit_buy(1, dec!(100)), Some(id), None).await;
        assert!(matches!(
            err,
            Err(OmsError::Broker(BrokerError::Network(_)))
        ));
        let order = oms.order(&id).unwrap();
        assert_eq!(order.status, OrderStatus::Unknown);
        assert!(order.reason.unwrap().contains("timed out"));
    }
}
