//! Broker-neutral trading types shared by every crate.
//!
//! Money and prices are `rust_decimal::Decimal`, never floats, so P&L and
//! tax figures add up to the paisa.

use chrono::{DateTime, FixedOffset, NaiveDate, Utc};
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
    /// NSE indices (NIFTY, BANKNIFTY): chartable, never tradable.
    #[serde(rename = "NSE_INDEX")]
    NseIndex,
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
            Exchange::NseIndex => "NSE_INDEX",
        };
        f.write_str(s)
    }
}

/// India Standard Time, UTC+05:30 all year (no daylight saving).
pub fn ist() -> FixedOffset {
    FixedOffset::east_opt(5 * 3600 + 30 * 60).expect("+05:30 is a valid offset")
}

/// The IST calendar date at `now`: the day market logic runs on.
pub fn ist_date(now: DateTime<Utc>) -> NaiveDate {
    now.with_timezone(&ist()).date_naive()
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

/// What kind of instrument a symbol-master row is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InstrumentKind {
    Index,
    Equity,
    Future,
    Option,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OptionType {
    #[serde(rename = "CE")]
    Call,
    #[serde(rename = "PE")]
    Put,
}

impl OptionType {
    pub fn code(self) -> &'static str {
        match self {
            OptionType::Call => "CE",
            OptionType::Put => "PE",
        }
    }
}

/// Which brokers list an instrument (docs/SPEC.md, Symbol master).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Availability {
    /// Both: chartable and tradable.
    Both,
    /// Chart only: no order broker lists it, or it is an index.
    DataOnly,
    /// Tradable, but the data source does not list it.
    OrdersOnly,
}

/// One row of the symbol master: an instrument in OpenAlgo's symbol format,
/// with its id at each broker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Instrument {
    pub key: InstrumentKey,
    /// Company or index name, for search and display.
    pub name: String,
    /// The exchange's token: the join key between the two brokers' files.
    pub exchange_token: String,
    pub isin: Option<String>,
    pub kind: InstrumentKind,
    pub expiry: Option<NaiveDate>,
    pub strike: Option<Decimal>,
    pub option_type: Option<OptionType>,
    pub lot_size: u32,
    pub tick_size: Decimal,
    /// Nuvama's token, e.g. `1594_NSE` (or `-29` for Nifty 50).
    pub nuvama_token: Option<String>,
    /// Dhan's security id, e.g. `1594`.
    pub dhan_security_id: Option<String>,
}

/// Why an order for an instrument is refused before it reaches a broker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotTradable {
    /// Not in the symbol master.
    Unknown,
    /// No order broker lists it, or it is an index.
    DataOnly,
    /// Its expiry date is before today (IST).
    Expired(NaiveDate),
}

impl fmt::Display for NotTradable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NotTradable::Unknown => f.write_str("is not in the symbol master"),
            NotTradable::DataOnly => f.write_str("can be charted but not traded"),
            NotTradable::Expired(d) => write!(f, "expired on {d}"),
        }
    }
}

impl Instrument {
    pub fn availability(&self) -> Availability {
        match (&self.nuvama_token, &self.dhan_security_id) {
            _ if self.kind == InstrumentKind::Index => Availability::DataOnly,
            (Some(_), Some(_)) => Availability::Both,
            (None, Some(_)) => Availability::OrdersOnly,
            _ => Availability::DataOnly,
        }
    }

    /// Past its expiry on `today` (IST). A contract trades on its expiry day.
    pub fn is_expired(&self, today: NaiveDate) -> bool {
        self.expiry.is_some_and(|e| e < today)
    }

    /// Whether an order for it may be placed on `today` (IST).
    pub fn tradable(&self, today: NaiveDate) -> Result<(), NotTradable> {
        if self.availability() == Availability::DataOnly {
            return Err(NotTradable::DataOnly);
        }
        match self.expiry {
            Some(e) if e < today => Err(NotTradable::Expired(e)),
            _ => Ok(()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Side {
    /// Lowercase is read too, as OpenAlgo does.
    #[serde(alias = "buy")]
    Buy,
    #[serde(alias = "sell")]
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
    /// Free-form name of the strategy that sent the order (OpenAlgo's
    /// `strategy`). Not the [`OrderTag`].
    #[serde(default)]
    pub strategy: Option<String>,
}

/// The one-off id Prism sends with a new order (Dhan `correlationId`) so a
/// retry finds the order instead of placing it twice (docs/adr/0004). The
/// broker holds it; the engine never stores it. A UUIDv7.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct OrderTag(pub Uuid);

impl OrderTag {
    pub fn new() -> Self {
        Self(Uuid::now_v7())
    }
}

impl Default for OrderTag {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for OrderTag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::str::FromStr for OrderTag {
    type Err = uuid::Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Uuid::parse_str(s).map(Self)
    }
}

/// The id a broker assigns to an order. With the broker's id, it is how
/// Prism names an order (docs/adr/0004).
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

/// An order as a broker reports it in its own order book, which is the
/// record (docs/adr/0004). Orders placed outside Prism look the same, with
/// no tag.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrokerOrder {
    pub broker_order_id: BrokerOrderId,
    /// Present when the broker carries Prism's tag back (Dhan
    /// `correlationId`); `None` for orders placed outside Prism.
    pub tag: Option<OrderTag>,
    /// The order as it stands: instrument, side, type, prices, quantity.
    pub request: OrderRequest,
    pub status: OrderStatus,
    pub filled_quantity: u32,
    pub average_price: Option<Decimal>,
    /// Why the order was rejected or cancelled, when the broker says.
    pub reason: Option<String>,
    /// When it last changed, if the broker says; for a fill, when it filled.
    pub updated_at: Option<DateTime<Utc>>,
}

/// One change to an order, pushed by a broker or found by polling. It
/// belongs to the broker whose stream carried it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OrderUpdate {
    pub broker_order_id: BrokerOrderId,
    pub tag: Option<OrderTag>,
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
    pub expect: OrderExpect,
}

/// What the sender of a modify says the order is. Nothing here can be
/// changed, so a difference refuses the modify.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OrderExpect {
    pub symbol: Option<String>,
    pub exchange: Option<Exchange>,
    pub side: Option<Side>,
    pub product: Option<Product>,
    pub order_type: Option<OrderType>,
}

impl OrderExpect {
    /// The first field, by its OpenAlgo name, in which `req` is different.
    fn differs_from(&self, req: &OrderRequest) -> Option<&'static str> {
        fn differs<T: PartialEq>(expected: &Option<T>, actual: &T) -> bool {
            expected.as_ref().is_some_and(|e| e != actual)
        }
        [
            ("symbol", differs(&self.symbol, &req.instrument.symbol)),
            (
                "exchange",
                differs(&self.exchange, &req.instrument.exchange),
            ),
            ("action", differs(&self.side, &req.side)),
            ("product", differs(&self.product, &req.product)),
            ("pricetype", differs(&self.order_type, &req.order_type)),
        ]
        .into_iter()
        .find_map(|(field, differs)| differs.then_some(field))
    }
}

impl OrderModify {
    /// The request as it stands after this change, or why the change cannot
    /// be made. A price of 0 means "does not apply", as in OpenAlgo; where
    /// the order needs that price, [`OrderRequest::validate`] refuses it.
    pub fn apply_to(&self, req: &OrderRequest) -> Result<OrderRequest, String> {
        if self.price.is_none() && self.trigger_price.is_none() && self.quantity.is_none() {
            return Err("give a price, trigger_price or quantity to change".into());
        }
        if let Some(field) = self.expect.differs_from(req) {
            return Err(format!(
                "the order has another {field}: only price, trigger_price and quantity can change"
            ));
        }
        let (priced, stops) = match req.order_type {
            OrderType::Market => (false, false),
            OrderType::Limit => (true, false),
            OrderType::StopLoss => (true, true),
            OrderType::StopLossMarket => (false, true),
        };
        let changed =
            |new: Option<Decimal>, current: Option<Decimal>, has: bool, name: &str| match new {
                None => Ok(current),
                Some(p) if has => Ok(Some(p)),
                Some(p) if p.is_zero() => Ok(current),
                Some(_) => Err(format!("this order type has no {name} to change")),
            };
        Ok(OrderRequest {
            price: changed(self.price, req.price, priced, "price")?,
            trigger_price: changed(
                self.trigger_price,
                req.trigger_price,
                stops,
                "trigger_price",
            )?,
            quantity: self.quantity.unwrap_or(req.quantity),
            ..req.clone()
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Position {
    pub instrument: InstrumentKey,
    pub product: Product,
    /// Positive = long, negative = short.
    pub net_quantity: i64,
    pub average_price: Decimal,
    /// The last price known for it, of any age.
    pub last_price: Option<Decimal>,
    pub realized_pnl: Decimal,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Tick {
    pub instrument: InstrumentKey,
    pub ltp: Decimal,
    pub volume: Option<u64>,
    pub time: DateTime<Utc>,
    /// The close of the trading day before, for the day's change; `None` if
    /// the feed did not give it.
    #[serde(default)]
    pub previous_close: Option<Decimal>,
}

/// The bar sizes brokers supply; any other is built from the largest one
/// that divides it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Timeframe {
    #[serde(rename = "1m")]
    Minute1,
    #[serde(rename = "5m")]
    Minute5,
    #[serde(rename = "15m")]
    Minute15,
    #[serde(rename = "1D")]
    Day1,
}

impl Timeframe {
    /// The minutes in a bar; `None` for a daily one.
    pub fn minutes(self) -> Option<u32> {
        match self {
            Self::Minute1 => Some(1),
            Self::Minute5 => Some(5),
            Self::Minute15 => Some(15),
            Self::Day1 => None,
        }
    }

    /// The largest bars of minutes that bars of `minutes` can be built from.
    pub fn dividing(minutes: u32) -> Self {
        match minutes {
            n if n % 15 == 0 => Self::Minute15,
            n if n % 5 == 0 => Self::Minute5,
            _ => Self::Minute1,
        }
    }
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
            strategy: None,
        }
    }

    fn priced(price: Decimal, trigger_price: Decimal) -> OrderModify {
        OrderModify {
            price: Some(price),
            trigger_price: Some(trigger_price),
            ..OrderModify::default()
        }
    }

    fn limit_100() -> OrderRequest {
        OrderRequest {
            price: Some(dec!(100)),
            ..req(OrderType::Limit)
        }
    }

    #[test]
    fn a_modify_changes_only_prices_and_quantity() {
        let order = limit_100();
        let same = OrderExpect {
            symbol: Some("INFY".into()),
            exchange: Some(Exchange::Nse),
            side: Some(Side::Buy),
            product: Some(Product::Cnc),
            order_type: Some(OrderType::Limit),
        };
        let change = |expect: OrderExpect| OrderModify {
            price: Some(dec!(101)),
            // OpenAlgo's "does not apply".
            trigger_price: Some(dec!(0)),
            quantity: Some(2),
            expect,
        };
        let out = change(same.clone()).apply_to(&order).unwrap();
        let expected = OrderRequest {
            price: Some(dec!(101)),
            quantity: 2,
            ..order.clone()
        };
        assert_eq!(out, expected);

        let differs = [
            (
                "symbol",
                OrderExpect {
                    symbol: Some("TCS".into()),
                    ..same.clone()
                },
            ),
            (
                "exchange",
                OrderExpect {
                    exchange: Some(Exchange::Bse),
                    ..same.clone()
                },
            ),
            (
                "action",
                OrderExpect {
                    side: Some(Side::Sell),
                    ..same.clone()
                },
            ),
            (
                "product",
                OrderExpect {
                    product: Some(Product::Mis),
                    ..same.clone()
                },
            ),
            (
                "pricetype",
                OrderExpect {
                    order_type: Some(OrderType::Market),
                    ..same
                },
            ),
        ];
        for (field, expect) in differs {
            let err = change(expect).apply_to(&order).unwrap_err();
            assert!(err.contains(field), "{field}: {err}");
        }
    }

    #[test]
    fn a_modify_needs_something_to_change() {
        assert!(OrderModify::default().apply_to(&limit_100()).is_err());
    }

    #[test]
    fn a_price_the_order_type_lacks_is_refused() {
        let zero = Decimal::ZERO;
        let trigger = priced(dec!(100), dec!(99));
        assert!(trigger.apply_to(&limit_100()).is_err());
        let market = req(OrderType::Market);
        assert!(priced(dec!(5), zero).apply_to(&market).is_err());
        assert_eq!(priced(zero, zero).apply_to(&market), Ok(market));
        let slm = OrderRequest {
            trigger_price: Some(dec!(99)),
            ..req(OrderType::StopLossMarket)
        };
        assert!(priced(dec!(5), dec!(98)).apply_to(&slm).is_err());
        let moved = priced(zero, dec!(98)).apply_to(&slm).unwrap();
        assert_eq!((moved.price, moved.trigger_price), (None, Some(dec!(98))));
    }

    #[test]
    fn zero_does_not_clear_a_price_the_order_needs() {
        let out = priced(dec!(0), dec!(0)).apply_to(&limit_100()).unwrap();
        assert!(out.validate().is_err());
    }

    fn future(expiry: NaiveDate) -> Instrument {
        Instrument {
            key: InstrumentKey::new(Exchange::Nfo, "NIFTY29DEC26FUT"),
            name: "NIFTY".into(),
            exchange_token: "58875".into(),
            isin: None,
            kind: InstrumentKind::Future,
            expiry: Some(expiry),
            strike: None,
            option_type: None,
            lot_size: 65,
            tick_size: dec!(0.1),
            nuvama_token: Some("58875_NFO".into()),
            dhan_security_id: Some("58875".into()),
        }
    }

    #[test]
    fn a_contract_trades_until_its_expiry_day() {
        let expiry = NaiveDate::from_ymd_opt(2026, 12, 29).unwrap();
        let fut = future(expiry);
        assert_eq!(fut.tradable(expiry), Ok(()));
        let next = expiry.succ_opt().unwrap();
        assert_eq!(fut.tradable(next), Err(NotTradable::Expired(expiry)));
        assert!(fut.is_expired(next));
    }

    #[test]
    fn data_only_and_indices_cannot_be_traded() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let mut row = future(NaiveDate::from_ymd_opt(2026, 12, 29).unwrap());
        row.dhan_security_id = None;
        assert_eq!(row.availability(), Availability::DataOnly);
        assert_eq!(row.tradable(today), Err(NotTradable::DataOnly));
        row.dhan_security_id = Some("1".into());
        row.nuvama_token = None;
        assert_eq!(row.availability(), Availability::OrdersOnly);
        assert_eq!(row.tradable(today), Ok(()));
        row.kind = InstrumentKind::Index;
        assert_eq!(row.availability(), Availability::DataOnly);
    }

    #[test]
    fn ist_date_turns_at_ist_midnight() {
        // 18:29 UTC is 23:59 IST; 18:30 UTC is the next IST day.
        let before = DateTime::parse_from_rfc3339("2026-12-20T18:29:00Z").unwrap();
        let after = DateTime::parse_from_rfc3339("2026-12-20T18:30:00Z").unwrap();
        assert_eq!(ist_date(before.into()).to_string(), "2026-12-20");
        assert_eq!(ist_date(after.into()).to_string(), "2026-12-21");
    }

    #[test]
    fn nse_index_is_spelled_as_openalgo_does() {
        assert_eq!(
            serde_json::to_string(&Exchange::NseIndex).unwrap(),
            "\"NSE_INDEX\""
        );
        assert_eq!(Exchange::NseIndex.to_string(), "NSE_INDEX");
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
    fn order_tags_sort_by_creation_and_round_trip() {
        let a = OrderTag::new();
        let b = OrderTag::new();
        assert!(a < b);
        assert_eq!(a.to_string().parse::<OrderTag>().unwrap(), a);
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
        let out = m.apply_to(&r).unwrap();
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
