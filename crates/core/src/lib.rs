//! Broker-neutral trading types shared by every crate.
//!
//! Money and prices are `rust_decimal::Decimal`, never floats, so P&L and
//! tax figures add up to the paisa.

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::fmt;
use uuid::Uuid;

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

/// The id Prism gives an order before any broker sees it, and the one the
/// app and API use for the order's whole life (docs/adr/0001). A UUIDv7, so
/// ids sort by creation time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ClientOrderId(pub Uuid);

impl ClientOrderId {
    pub fn new() -> Self {
        Self(Uuid::now_v7())
    }
}

impl Default for ClientOrderId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for ClientOrderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::str::FromStr for ClientOrderId {
    type Err = uuid::Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Uuid::parse_str(s).map(Self)
    }
}

/// The id a broker assigns once it accepts an order.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BrokerOrderId(pub String);

impl fmt::Display for BrokerOrderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Order lifecycle: `Pending` (sent, not yet acknowledged) → `Open` →
/// `Complete`, `Cancelled` or `Rejected`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderStatus {
    Pending,
    Open,
    Complete,
    Cancelled,
    Rejected,
    Unknown,
}

impl OrderStatus {
    /// Complete, cancelled and rejected orders never change again.
    pub fn is_final(self) -> bool {
        matches!(self, Self::Complete | Self::Cancelled | Self::Rejected)
    }
}

/// An order as the OMS keeps it, whichever broker it went to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Order {
    pub client_order_id: ClientOrderId,
    /// The broker plugin the order was sent to, e.g. `"paper"`.
    pub broker_id: String,
    /// Set once the broker acknowledges the order.
    pub broker_order_id: Option<BrokerOrderId>,
    pub request: OrderRequest,
    pub status: OrderStatus,
    pub filled_quantity: u32,
    pub average_price: Option<Decimal>,
    /// Why the order was rejected or cancelled, when the broker says.
    pub reason: Option<String>,
    pub updated_at: DateTime<Utc>,
}

/// An order as a broker reports it in its own order book.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrokerOrder {
    pub broker_order_id: BrokerOrderId,
    /// Present when the broker carries Prism's id back (Dhan `correlationId`).
    pub client_order_id: Option<ClientOrderId>,
    pub instrument: InstrumentKey,
    pub side: Side,
    pub quantity: u32,
    pub filled_quantity: u32,
    pub average_price: Option<Decimal>,
    pub status: OrderStatus,
}

/// One change to an order, pushed by a broker or found by polling.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OrderUpdate {
    pub client_order_id: ClientOrderId,
    pub broker_order_id: Option<BrokerOrderId>,
    pub status: OrderStatus,
    pub filled_quantity: u32,
    pub average_price: Option<Decimal>,
    pub reason: Option<String>,
    pub time: DateTime<Utc>,
}

/// A change to an open order. `None` keeps the current value; the order
/// keeps its id.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OrderModify {
    pub price: Option<Decimal>,
    pub trigger_price: Option<Decimal>,
    pub quantity: Option<u32>,
}

impl OrderModify {
    /// The request as it stands after this change.
    pub fn apply_to(&self, req: &OrderRequest) -> OrderRequest {
        let mut out = req.clone();
        if let Some(p) = self.price {
            out.price = Some(p);
        }
        if let Some(t) = self.trigger_price {
            out.trigger_price = Some(t);
        }
        if let Some(q) = self.quantity {
            out.quantity = q;
        }
        out
    }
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

/// The bar sizes brokers supply; any N-minute bar is built from `Minute1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Timeframe {
    #[serde(rename = "1m")]
    Minute1,
    #[serde(rename = "1D")]
    Day1,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Candle {
    /// Start of the bar, in UTC.
    pub time: DateTime<Utc>,
    pub open: Decimal,
    pub high: Decimal,
    pub low: Decimal,
    pub close: Decimal,
    pub volume: u64,
}

/// A group of settings stored as one JSON row of the `settings` table. A
/// missing row means `Default`, and fields missing from a stored row take
/// their defaults too, so adding a field needs no migration.
pub trait SettingsSection: Serialize + serde::de::DeserializeOwned + Default {
    /// The row key, e.g. `"risk"`.
    const KEY: &'static str;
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
    fn client_order_ids_sort_by_creation_and_round_trip() {
        let a = ClientOrderId::new();
        let b = ClientOrderId::new();
        assert!(a < b);
        assert_eq!(a.to_string().parse::<ClientOrderId>().unwrap(), a);
        assert_eq!(a.0.get_version_num(), 7);
        let json = serde_json::to_string(&a).unwrap();
        assert_eq!(json, format!("\"{a}\""));
    }

    #[test]
    fn modify_keeps_unchanged_fields() {
        let mut r = req(OrderType::StopLoss);
        r.price = Some(dec!(100));
        r.trigger_price = Some(dec!(99));
        let m = OrderModify {
            price: Some(dec!(101)),
            ..OrderModify::default()
        };
        let out = m.apply_to(&r);
        assert_eq!(out.price, Some(dec!(101)));
        assert_eq!(out.trigger_price, Some(dec!(99)));
        assert_eq!(out.quantity, 1);
    }

    #[test]
    fn final_statuses() {
        assert!(!OrderStatus::Pending.is_final());
        assert!(!OrderStatus::Open.is_final());
        assert!(OrderStatus::Complete.is_final());
        assert!(OrderStatus::Rejected.is_final());
    }

    #[test]
    fn displays_like_openalgo() {
        assert_eq!(
            InstrumentKey::new(Exchange::Nfo, "NIFTY").to_string(),
            "NFO:NIFTY"
        );
    }
}
