//! A paper broker: fills every order immediately at its limit or trigger
//! price. Good enough for Phase 1 and for demoing the app without a
//! broker account; a tick-driven simulator replaces it later.

use async_trait::async_trait;
use prism_broker::{BrokerError, BrokerResult, ExecutionBroker};
use prism_core::*;
use rust_decimal::Decimal;
use std::collections::HashMap;
use tokio::sync::Mutex;

#[derive(Default)]
pub struct PaperBroker {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    orders: Vec<Order>,
    positions: HashMap<(InstrumentKey, Product), Position>,
}

#[async_trait]
impl ExecutionBroker for PaperBroker {
    fn id(&self) -> &'static str {
        "paper"
    }

    async fn place_order(&self, req: &OrderRequest) -> BrokerResult<OrderId> {
        req.validate().map_err(BrokerError::Rejected)?;
        let price = req.price.or(req.trigger_price).ok_or_else(|| {
            BrokerError::Rejected("paper broker needs a price until live ticks are wired in".into())
        })?;
        let id = OrderId(format!("paper-{}", uuid::Uuid::new_v4().simple()));
        let mut st = self.state.lock().await;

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

        st.orders.push(Order {
            id: id.clone(),
            instrument: req.instrument.clone(),
            side: req.side,
            quantity: req.quantity,
            filled_quantity: req.quantity,
            average_price: Some(price),
            status: OrderStatus::Complete,
        });
        Ok(id)
    }

    async fn cancel_order(&self, _id: &OrderId) -> BrokerResult<()> {
        Err(BrokerError::Rejected("paper orders fill instantly".into()))
    }

    async fn orders(&self) -> BrokerResult<Vec<Order>> {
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
