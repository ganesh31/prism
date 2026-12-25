//! The trade book: today's fills, read from the order book.
//!
//! One row per order with a fill, because the MVP has no partial fills. In
//! OpenAlgo it is one row per fill; only the idea is shared, no code.

use crate::pnl::paise;
use chrono::{DateTime, Utc};
use prism_core::{BrokerOrder, BrokerOrderId, InstrumentKey, Product, Side};
use rust_decimal::Decimal;

/// What an order bought or sold, with the broker that holds it.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct TradeRow {
    pub broker: &'static str,
    pub broker_order_id: BrokerOrderId,
    pub instrument: InstrumentKey,
    pub side: Side,
    pub product: Product,
    /// The filled quantity, which is all of it unless the rest was cancelled.
    pub quantity: u32,
    /// `None` when the broker does not say; the trade still shows.
    pub average_price: Option<Decimal>,
    /// Quantity times average price, to the paisa.
    pub trade_value: Option<Decimal>,
    /// When it filled, if the broker says.
    pub time: Option<DateTime<Utc>>,
}

impl TradeRow {
    /// `None` for an order without a fill.
    pub fn of(broker: &'static str, order: &BrokerOrder) -> Option<Self> {
        let quantity = Some(order.filled_quantity).filter(|&q| q > 0)?;
        let value = |price| paise(price * Decimal::from(quantity));
        Some(Self {
            broker,
            broker_order_id: order.broker_order_id.clone(),
            instrument: order.request.instrument.clone(),
            side: order.request.side,
            product: order.request.product,
            quantity,
            average_price: order.average_price,
            trade_value: order.average_price.map(value),
            time: order.updated_at,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::limit_buy;
    use prism_core::OrderStatus;
    use rust_decimal_macros::dec;

    fn order(status: OrderStatus, filled: u32, average_price: Option<Decimal>) -> BrokerOrder {
        BrokerOrder {
            broker_order_id: BrokerOrderId("1".into()),
            tag: None,
            request: limit_buy(10, dec!(1501)),
            status,
            filled_quantity: filled,
            average_price,
            reason: None,
            updated_at: DateTime::from_timestamp(1_800_000_000, 0),
        }
    }

    #[test]
    fn only_filled_orders_are_trades() {
        for unfilled in [
            OrderStatus::Open,
            OrderStatus::Cancelled,
            OrderStatus::Rejected,
        ] {
            assert_eq!(TradeRow::of("paper", &order(unfilled, 0, None)), None);
        }
        let filled = order(OrderStatus::Complete, 10, Some(dec!(1500.0555)));
        let row = TradeRow::of("paper", &filled).unwrap();
        assert_eq!((row.broker, row.quantity), ("paper", 10));
        assert_eq!(row.average_price, Some(dec!(1500.0555)));
        assert_eq!(row.trade_value, Some(dec!(15000.56)));
        assert_eq!(row.time, filled.updated_at);
        assert_eq!(row.instrument, filled.request.instrument);
    }

    #[test]
    fn a_part_filled_cancelled_order_is_a_trade() {
        let part = order(OrderStatus::Cancelled, 4, Some(dec!(1500)));
        let row = TradeRow::of("dhan_sandbox", &part).unwrap();
        assert_eq!(row.quantity, 4);
        assert_eq!(row.trade_value, Some(dec!(6000)));
    }

    #[test]
    fn a_fill_without_a_price_is_still_shown() {
        let row = TradeRow::of("dhan_sandbox", &order(OrderStatus::Complete, 10, None)).unwrap();
        assert_eq!((row.average_price, row.trade_value), (None, None));
    }
}
