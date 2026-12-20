//! A paper broker: fills every order immediately at its limit or trigger
//! price. Good enough until resting orders and trade-through fills arrive
//! with paper broker v2 (P-13).

use async_trait::async_trait;
use prism_broker::{
    BrokerError, BrokerPlugin, BrokerResult, Capabilities, ExecutionBroker, SessionStatus,
};
use prism_core::*;
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{Mutex, broadcast};

pub struct PaperBroker {
    state: Mutex<State>,
    updates: broadcast::Sender<OrderUpdate>,
}

impl Default for PaperBroker {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            updates: broadcast::channel(1024).0,
        }
    }
}

#[derive(Default)]
struct State {
    orders: Vec<BrokerOrder>,
    /// So a retried place with the same client order id fills only once.
    by_client_id: HashMap<ClientOrderId, BrokerOrderId>,
    positions: HashMap<(InstrumentKey, Product), Position>,
}

#[async_trait]
impl ExecutionBroker for PaperBroker {
    fn id(&self) -> &'static str {
        PAPER_ID
    }

    async fn place_order(
        &self,
        client_order_id: &ClientOrderId,
        req: &OrderRequest,
    ) -> BrokerResult<BrokerOrderId> {
        req.validate().map_err(BrokerError::Rejected)?;
        let mut st = self.state.lock().await;
        if let Some(existing) = st.by_client_id.get(client_order_id) {
            return Ok(existing.clone());
        }
        let price = req.price.or(req.trigger_price).ok_or_else(|| {
            BrokerError::Rejected("paper broker needs a price until live ticks are wired in".into())
        })?;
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
            client_order_id: Some(*client_order_id),
            instrument: req.instrument.clone(),
            side: req.side,
            quantity: req.quantity,
            filled_quantity: req.quantity,
            average_price: Some(price),
            status: OrderStatus::Complete,
        });
        st.by_client_id.insert(*client_order_id, id.clone());
        drop(st);

        // No receiver yet is fine: the OMS also records the fill from this
        // call's result.
        let _ = self.updates.send(OrderUpdate {
            client_order_id: *client_order_id,
            broker_order_id: Some(id.clone()),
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

/// Paper trading as an entry in the order slot. Always logged in.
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

/// Weighted-average position accounting. Closing quantity books realized
/// P&L against the average price; a flip opens the remainder at the fill.
fn apply_fill(pos: &mut Position, qty: i64, price: Decimal) {
    let old = pos.net_quantity;
    let new = old + qty;
    if old == 0 || old.signum() == qty.signum() {
        let total = pos.average_price * Decimal::from(old.abs()) + price * Decimal::from(qty.abs());
        pos.average_price = total / Decimal::from(new.abs());
    } else {
        let closed = qty.abs().min(old.abs());
        let per_unit = (price - pos.average_price) * Decimal::from(old.signum());
        pos.realized_pnl += per_unit * Decimal::from(closed);
        if new == 0 {
            pos.average_price = Decimal::ZERO;
        } else if new.signum() != old.signum() {
            pos.average_price = price;
        }
    }
    pos.net_quantity = new;
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn flat() -> Position {
        Position {
            instrument: InstrumentKey::new(Exchange::Nse, "TCS"),
            product: Product::Mis,
            net_quantity: 0,
            average_price: Decimal::ZERO,
            realized_pnl: Decimal::ZERO,
        }
    }

    #[test]
    fn average_then_close_for_profit() {
        let mut p = flat();
        apply_fill(&mut p, 10, dec!(100));
        apply_fill(&mut p, 10, dec!(110));
        assert_eq!(p.average_price, dec!(105));
        apply_fill(&mut p, -20, dec!(120));
        assert_eq!(p.net_quantity, 0);
        assert_eq!(p.realized_pnl, dec!(300));
    }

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
            tag: None,
        }
    }

    #[tokio::test]
    async fn same_client_id_fills_once() {
        let paper = PaperBroker::default();
        let id = ClientOrderId::new();
        let a = paper.place_order(&id, &buy(10, dec!(100))).await.unwrap();
        let b = paper.place_order(&id, &buy(10, dec!(100))).await.unwrap();
        assert_eq!(a, b);
        assert_eq!(paper.orders().await.unwrap().len(), 1);
        assert_eq!(paper.positions().await.unwrap()[0].net_quantity, 10);
    }

    #[tokio::test]
    async fn emits_a_complete_update() {
        let paper = PaperBroker::default();
        let mut rx = paper.order_updates();
        let id = ClientOrderId::new();
        let broker_id = paper.place_order(&id, &buy(5, dec!(200))).await.unwrap();
        let u = rx.try_recv().unwrap();
        assert_eq!(u.client_order_id, id);
        assert_eq!(u.broker_order_id, Some(broker_id));
        assert_eq!(u.status, OrderStatus::Complete);
        assert_eq!(u.filled_quantity, 5);
        assert_eq!(u.average_price, Some(dec!(200)));
    }

    #[tokio::test]
    async fn modify_and_cancel_reject_until_orders_can_rest() {
        let paper = PaperBroker::default();
        let id = ClientOrderId::new();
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

    #[test]
    fn flip_long_to_short() {
        let mut p = flat();
        apply_fill(&mut p, 5, dec!(200));
        apply_fill(&mut p, -8, dec!(190));
        assert_eq!(p.realized_pnl, dec!(-50));
        assert_eq!(p.net_quantity, -3);
        assert_eq!(p.average_price, dec!(190));
    }
}
