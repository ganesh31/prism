//! A paper broker: fills every order immediately. LIMIT and SL fill at
//! their limit price; MARKET and SL-M at the feed's last price, the one the
//! risk checks value them at, never at a price in the request. Good enough
//! until resting orders and trade-through fills arrive with paper broker v2
//! (P-13).
//!
//! Paper is a broker, so it keeps its own order book, the record for paper
//! orders (docs/adr/0004), and the tag of each order so a retry fills once.
//! Both are in memory until P-13 saves them.

// The broker moves onto it in P-13's next commits.
#[allow(dead_code)]
mod book;
mod hours;

pub use hours::{DayTimes, PaperHours, paper_day};

use async_trait::async_trait;
use book::apply_fill;
use prism_broker::{
    BrokerError, BrokerPlugin, BrokerResult, Capabilities, ExecutionBroker, SessionStatus,
};
use prism_core::*;
use prism_feed::{LastPrice, NoPrices};
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{Mutex, broadcast};

pub struct PaperBroker {
    id: &'static str,
    state: Mutex<State>,
    updates: broadcast::Sender<OrderUpdate>,
    /// Fills MARKET and SL-M orders.
    prices: Arc<dyn LastPrice>,
}

/// Without prices: every MARKET and SL-M order is rejected.
impl Default for PaperBroker {
    fn default() -> Self {
        Self::new(Arc::new(NoPrices))
    }
}

impl PaperBroker {
    /// Fills MARKET and SL-M orders at `prices` (the feed bus).
    pub fn new(prices: Arc<dyn LastPrice>) -> Self {
        Self {
            id: PAPER_ID,
            state: Mutex::default(),
            updates: broadcast::channel(1024).0,
            prices,
        }
    }

    /// A replay's own paper broker. It has another id, so a modify or cancel
    /// meant for one of the two never reaches the other.
    pub fn for_replay(prices: Arc<dyn LastPrice>) -> Self {
        Self {
            id: REPLAY_ID,
            ..Self::new(prices)
        }
    }
}

#[derive(Default)]
struct State {
    orders: Vec<BrokerOrder>,
    /// So a retried place with the same tag fills only once.
    by_tag: HashMap<OrderTag, BrokerOrderId>,
    positions: HashMap<(InstrumentKey, Product), Position>,
}

#[async_trait]
impl ExecutionBroker for PaperBroker {
    fn id(&self) -> &'static str {
        self.id
    }

    async fn place_order(&self, tag: &OrderTag, req: &OrderRequest) -> BrokerResult<BrokerOrderId> {
        req.validate().map_err(BrokerError::Rejected)?;
        let mut st = self.state.lock().await;
        if let Some(existing) = st.by_tag.get(tag) {
            return Ok(existing.clone());
        }
        let price = match req.order_type {
            OrderType::Limit | OrderType::StopLoss => req.price,
            OrderType::Market | OrderType::StopLossMarket => {
                self.prices.last_price(&req.instrument)
            }
        }
        .ok_or_else(|| BrokerError::Rejected("no recent last price to fill at".into()))?;
        let id = BrokerOrderId(format!("paper-{}", uuid::Uuid::new_v4().simple()));

        let signed = match req.side {
            Side::Buy => i64::from(req.quantity),
            Side::Sell => -i64::from(req.quantity),
        };
        let pos = st
            .positions
            .entry((req.instrument.clone(), req.product))
            .or_insert_with(|| Position {
                instrument: req.instrument.clone(),
                product: req.product,
                net_quantity: 0,
                average_price: Decimal::ZERO,
                realized_pnl: Decimal::ZERO,
            });
        apply_fill(pos, signed, price);

        st.orders.push(BrokerOrder {
            broker_order_id: id.clone(),
            tag: Some(*tag),
            request: req.clone(),
            status: OrderStatus::Complete,
            filled_quantity: req.quantity,
            average_price: Some(price),
            reason: None,
        });
        st.by_tag.insert(*tag, id.clone());
        drop(st);

        // No receiver yet is fine: the order book has the fill.
        let _ = self.updates.send(OrderUpdate {
            broker_order_id: id.clone(),
            tag: Some(*tag),
            status: OrderStatus::Complete,
            filled_quantity: req.quantity,
            average_price: Some(price),
            reason: None,
            time: chrono::Utc::now(),
        });
        Ok(id)
    }

    async fn modify_order(&self, _id: &BrokerOrderId, _updated: &OrderRequest) -> BrokerResult<()> {
        Err(BrokerError::Rejected("order is not open".into()))
    }

    async fn cancel_order(&self, _id: &BrokerOrderId) -> BrokerResult<()> {
        Err(BrokerError::Rejected("order is not open".into()))
    }

    async fn orders(&self) -> BrokerResult<Vec<BrokerOrder>> {
        Ok(self.state.lock().await.orders.clone())
    }

    async fn positions(&self) -> BrokerResult<Vec<Position>> {
        Ok(self
            .state
            .lock()
            .await
            .positions
            .values()
            .cloned()
            .collect())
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
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn buy(qty: u32, price: Decimal) -> OrderRequest {
        OrderRequest {
            instrument: InstrumentKey::new(Exchange::Nse, "TCS"),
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

    #[tokio::test]
    async fn same_tag_fills_once() {
        let paper = PaperBroker::default();
        let id = OrderTag::new();
        let a = paper.place_order(&id, &buy(10, dec!(100))).await.unwrap();
        let b = paper.place_order(&id, &buy(10, dec!(100))).await.unwrap();
        assert_eq!(a, b);
        assert_eq!(paper.orders().await.unwrap().len(), 1);
        assert_eq!(paper.positions().await.unwrap()[0].net_quantity, 10);
    }

    #[tokio::test]
    async fn market_and_slm_fill_at_the_last_price_never_the_requests() {
        struct At(Decimal);
        impl LastPrice for At {
            fn last_price(&self, _: &InstrumentKey) -> Option<Decimal> {
                Some(self.0)
            }
        }
        for order_type in [OrderType::Market, OrderType::StopLossMarket] {
            let req = OrderRequest {
                order_type,
                trigger_price: Some(dec!(90000)),
                ..buy(5, dec!(90000))
            };
            let paper = PaperBroker::new(Arc::new(At(dec!(200))));
            paper.place_order(&OrderTag::new(), &req).await.unwrap();
            let book = paper.orders().await.unwrap();
            assert_eq!(book[0].average_price, Some(dec!(200)));
            // No last price: rejected, not filled at the request's.
            let paper = PaperBroker::default();
            let refused = paper.place_order(&OrderTag::new(), &req).await;
            assert!(matches!(refused, Err(BrokerError::Rejected(_))));
            assert!(paper.orders().await.unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn emits_a_complete_update() {
        let paper = PaperBroker::default();
        let mut rx = paper.order_updates();
        let id = OrderTag::new();
        let broker_id = paper.place_order(&id, &buy(5, dec!(200))).await.unwrap();
        let u = rx.try_recv().unwrap();
        assert_eq!(u.tag, Some(id));
        assert_eq!(u.broker_order_id, broker_id);
        assert_eq!(u.status, OrderStatus::Complete);
        assert_eq!(u.filled_quantity, 5);
        assert_eq!(u.average_price, Some(dec!(200)));
    }

    #[tokio::test]
    async fn modify_and_cancel_reject_until_orders_can_rest() {
        let paper = PaperBroker::default();
        let id = OrderTag::new();
        let broker_id = paper.place_order(&id, &buy(1, dec!(1))).await.unwrap();
        let err = paper.modify_order(&broker_id, &buy(2, dec!(1))).await;
        assert!(matches!(err, Err(BrokerError::Rejected(m)) if m == "order is not open"));
        assert!(paper.cancel_order(&broker_id).await.is_err());
    }

    #[test]
    fn plugin_offers_orders_only_and_is_logged_in() {
        let plugin = PaperPlugin::new(Arc::new(PaperBroker::default()));
        let caps = plugin.capabilities();
        assert!(caps.orders && !caps.live_data && !caps.history);
        assert_eq!(plugin.session_status(), SessionStatus::LoggedIn);
        assert!(plugin.execution().is_some());
        assert!(plugin.market_data().is_none());
    }
}
