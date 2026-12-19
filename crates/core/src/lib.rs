//! Broker-neutral trading types shared by every crate.
//!
//! Money and prices are `rust_decimal::Decimal`, never floats, so P&L and
//! tax figures add up to the paisa.

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::fmt;

/// Exchange codes, using OpenAlgo's common symbology.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Exchange {
    Nse,
    Bse,
    /// NSE futures & options
    Nfo,
    /// BSE futures & options
    Bfo,
    /// NSE currency derivatives
    Cds,
    /// BSE currency derivatives
    Bcd,
    Mcx,
}

impl fmt::Display for Exchange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Exchange::Nse => "NSE",
            Exchange::Bse => "BSE",
            Exchange::Nfo => "NFO",
            Exchange::Bfo => "BFO",
            Exchange::Cds => "CDS",
            Exchange::Bcd => "BCD",
            Exchange::Mcx => "MCX",
        };
        f.write_str(s)
    }
}

/// An instrument as the platform names it, e.g. `NSE:INFY`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct InstrumentKey {
    pub exchange: Exchange,
    pub symbol: String,
}

impl InstrumentKey {
    pub fn new(exchange: Exchange, symbol: impl Into<String>) -> Self {
        Self {
            exchange,
            symbol: symbol.into(),
        }
    }
}

impl fmt::Display for InstrumentKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.exchange, self.symbol)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Side {
    Buy,
    Sell,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OrderType {
    #[serde(rename = "MARKET")]
    Market,
    #[serde(rename = "LIMIT")]
    Limit,
    /// Stop-loss limit: needs both `price` and `trigger_price`.
    #[serde(rename = "SL")]
    StopLoss,
    /// Stop-loss market: needs `trigger_price`.
    #[serde(rename = "SL-M")]
    StopLossMarket,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Product {
    /// Delivery (equity)
    Cnc,
    /// Intraday
    Mis,
    /// Overnight derivatives
    Nrml,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "UPPERCASE")]
pub enum Validity {
    #[default]
    Day,
    Ioc,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OrderRequest {
    pub instrument: InstrumentKey,
    pub side: Side,
    pub quantity: u32,
    pub order_type: OrderType,
    pub product: Product,
    #[serde(default)]
    pub price: Option<Decimal>,
    #[serde(default)]
    pub trigger_price: Option<Decimal>,
    #[serde(default)]
    pub validity: Validity,
    /// Free-form tag for tracing an order back to its strategy.
    #[serde(default)]
    pub tag: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OrderId(pub String);

impl fmt::Display for OrderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderStatus {
    Open,
    Complete,
    Cancelled,
    Rejected,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Order {
    pub id: OrderId,
    pub instrument: InstrumentKey,
    pub side: Side,
    pub quantity: u32,
    pub filled_quantity: u32,
    pub average_price: Option<Decimal>,
    pub status: OrderStatus,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Position {
    pub instrument: InstrumentKey,
    pub product: Product,
    /// Positive = long, negative = short.
    pub net_quantity: i64,
    pub average_price: Decimal,
    pub realized_pnl: Decimal,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Tick {
    pub instrument: InstrumentKey,
    pub ltp: Decimal,
    pub volume: Option<u64>,
    pub time: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Candle {
    pub time: DateTime<Utc>,
    pub open: Decimal,
    pub high: Decimal,
    pub low: Decimal,
    pub close: Decimal,
    pub volume: u64,
}

impl OrderRequest {
    /// Checks that the price fields match the order type, before any
    /// request reaches a broker.
    pub fn validate(&self) -> Result<(), String> {
        if self.quantity == 0 {
            return Err("quantity must be greater than zero".into());
        }
        let positive = |p: Option<Decimal>| p.is_some_and(|v| v > Decimal::ZERO);
        match self.order_type {
            OrderType::Market => Ok(()),
            OrderType::Limit if !positive(self.price) => Err("LIMIT needs a price".into()),
            OrderType::StopLoss if !positive(self.price) || !positive(self.trigger_price) => {
                Err("SL needs a price and a trigger price".into())
            }
            OrderType::StopLossMarket if !positive(self.trigger_price) => {
                Err("SL-M needs a trigger price".into())
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn req(order_type: OrderType) -> OrderRequest {
        OrderRequest {
            instrument: InstrumentKey::new(Exchange::Nse, "INFY"),
            side: Side::Buy,
            quantity: 1,
            order_type,
            product: Product::Cnc,
            price: None,
            trigger_price: None,
            validity: Validity::Day,
            tag: None,
        }
    }

    #[test]
    fn limit_requires_price() {
        assert!(req(OrderType::Limit).validate().is_err());
        let mut r = req(OrderType::Limit);
        r.price = Some(dec!(1500.05));
        assert!(r.validate().is_ok());
    }

    #[test]
    fn sl_m_requires_trigger() {
        assert!(req(OrderType::StopLossMarket).validate().is_err());
    }

    #[test]
    fn displays_like_openalgo() {
        assert_eq!(
            InstrumentKey::new(Exchange::Nfo, "NIFTY").to_string(),
            "NFO:NIFTY"
        );
    }
}
