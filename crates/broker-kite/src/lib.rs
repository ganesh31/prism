//! Zerodha Kite Connect v3 adapter — order execution only.
//!
//! The free Kite Connect Personal plan covers orders, positions and holdings
//! but no market data, so market data comes from another `MarketData`
//! source. Endpoints and fields follow OpenAlgo's Zerodha plugin
//! (`broker/zerodha`, AGPL-3.0, (c) Rajandran R / marketcalls). See NOTICE.

use async_trait::async_trait;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::Value;
use td_broker::{BrokerError, BrokerResult, ExecutionBroker};
use td_core::*;

pub const BASE_URL: &str = "https://api.kite.trade";

pub struct KiteConfig {
    pub api_key: String,
    /// From the daily login flow (request_token -> access_token).
    pub access_token: String,
}

pub struct Kite {
    cfg: KiteConfig,
    http: reqwest::Client,
}

impl Kite {
    pub fn new(cfg: KiteConfig) -> Self {
        Self {
            cfg,
            http: reqwest::Client::new(),
        }
    }

    fn headers(&self) -> BrokerResult<HeaderMap> {
        let mut h = HeaderMap::new();
        h.insert("X-Kite-Version", HeaderValue::from_static("3"));
        let auth = format!("token {}:{}", self.cfg.api_key, self.cfg.access_token);
        h.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&auth).map_err(|e| BrokerError::Decode(e.to_string()))?,
        );
        Ok(h)
    }

    async fn send(&self, req: reqwest::RequestBuilder) -> BrokerResult<Value> {
        let resp = req
            .headers(self.headers()?)
            .send()
            .await
            .map_err(|e| BrokerError::Network(e.to_string()))?;
        let status = resp.status();
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        match status.as_u16() {
            200..=299 => Ok(body["data"].clone()),
            403 => Err(BrokerError::Unauthorized),
            429 => Err(BrokerError::RateLimited),
            _ => Err(BrokerError::Rejected(
                body["message"]
                    .as_str()
                    .unwrap_or("unknown error")
                    .to_owned(),
            )),
        }
    }
}

fn product(p: Product) -> &'static str {
    match p {
        Product::Cnc => "CNC",
        Product::Mis => "MIS",
        Product::Nrml => "NRML",
    }
}

fn order_type(t: OrderType) -> &'static str {
    match t {
        OrderType::Market => "MARKET",
        OrderType::Limit => "LIMIT",
        OrderType::StopLoss => "SL",
        OrderType::StopLossMarket => "SL-M",
    }
}

fn parse_exchange(s: &str) -> Option<Exchange> {
    Some(match s {
        "NSE" => Exchange::Nse,
        "BSE" => Exchange::Bse,
        "NFO" => Exchange::Nfo,
        "BFO" => Exchange::Bfo,
        "CDS" => Exchange::Cds,
        "BCD" => Exchange::Bcd,
        "MCX" => Exchange::Mcx,
        _ => return None,
    })
}

/// Form fields for `POST /orders/regular`. Kite uses exchange trading
/// symbols directly, so no symbol lookup is needed for equities.
pub fn order_form(req: &OrderRequest) -> Vec<(&'static str, String)> {
    let mut f = vec![
        ("tradingsymbol", req.instrument.symbol.clone()),
        ("exchange", req.instrument.exchange.to_string()),
        (
            "transaction_type",
            match req.side {
                Side::Buy => "BUY",
                Side::Sell => "SELL",
            }
            .into(),
        ),
        ("order_type", order_type(req.order_type).into()),
        ("quantity", req.quantity.to_string()),
        ("product", product(req.product).into()),
        (
            "validity",
            match req.validity {
                Validity::Day => "DAY",
                Validity::Ioc => "IOC",
            }
            .into(),
        ),
    ];
    if let Some(p) = req.price {
        f.push(("price", p.to_string()));
    }
    if let Some(t) = req.trigger_price {
        f.push(("trigger_price", t.to_string()));
    }
    if matches!(
        req.order_type,
        OrderType::Market | OrderType::StopLossMarket
    ) {
        // Kite requires market protection on market orders; -1 = Kite's automatic value.
        f.push(("market_protection", "-1".into()));
    }
    if let Some(tag) = &req.tag {
        // Kite tags are limited to 20 characters.
        f.push(("tag", tag.chars().take(20).collect()));
    }
    f
}

#[derive(Deserialize)]
struct KiteOrder {
    order_id: String,
    status: String,
    tradingsymbol: String,
    exchange: String,
    transaction_type: String,
    quantity: u32,
    #[serde(default)]
    filled_quantity: u32,
    average_price: Option<Decimal>,
}

#[derive(Deserialize)]
struct KitePosition {
    tradingsymbol: String,
    exchange: String,
    product: String,
    quantity: i64,
    average_price: Decimal,
    #[serde(default)]
    realised: Decimal,
}

fn decode<T: serde::de::DeserializeOwned>(v: Value) -> BrokerResult<T> {
    serde_json::from_value(v).map_err(|e| BrokerError::Decode(e.to_string()))
}

#[async_trait]
impl ExecutionBroker for Kite {
    fn id(&self) -> &'static str {
        "kite"
    }

    async fn place_order(&self, req: &OrderRequest) -> BrokerResult<OrderId> {
        req.validate().map_err(BrokerError::Rejected)?;
        let data = self
            .send(
                self.http
                    .post(format!("{BASE_URL}/orders/regular"))
                    .form(&order_form(req)),
            )
            .await?;
        data["order_id"]
            .as_str()
            .map(|s| OrderId(s.to_owned()))
            .ok_or_else(|| BrokerError::Decode(data.to_string()))
    }

    async fn cancel_order(&self, id: &OrderId) -> BrokerResult<()> {
        self.send(self.http.delete(format!("{BASE_URL}/orders/regular/{id}")))
            .await?;
        Ok(())
    }

    async fn orders(&self) -> BrokerResult<Vec<Order>> {
        let rows: Vec<KiteOrder> = decode(
            self.send(self.http.get(format!("{BASE_URL}/orders")))
                .await?,
        )?;
        Ok(rows
            .into_iter()
            .filter_map(|o| {
                Some(Order {
                    id: OrderId(o.order_id),
                    instrument: InstrumentKey::new(parse_exchange(&o.exchange)?, o.tradingsymbol),
                    side: if o.transaction_type == "SELL" {
                        Side::Sell
                    } else {
                        Side::Buy
                    },
                    quantity: o.quantity,
                    filled_quantity: o.filled_quantity,
                    average_price: o.average_price.filter(|p| !p.is_zero()),
                    status: match o.status.as_str() {
                        "COMPLETE" => OrderStatus::Complete,
                        "CANCELLED" => OrderStatus::Cancelled,
                        "REJECTED" => OrderStatus::Rejected,
                        "OPEN" | "TRIGGER PENDING" | "OPEN PENDING" | "PUT ORDER REQ RECEIVED" => {
                            OrderStatus::Open
                        }
                        _ => OrderStatus::Unknown,
                    },
                })
            })
            .collect())
    }

    async fn positions(&self) -> BrokerResult<Vec<Position>> {
        let data = self
            .send(self.http.get(format!("{BASE_URL}/portfolio/positions")))
            .await?;
        let rows: Vec<KitePosition> = decode(data["net"].clone())?;
        Ok(rows
            .into_iter()
            .filter_map(|p| {
                Some(Position {
                    instrument: InstrumentKey::new(parse_exchange(&p.exchange)?, p.tradingsymbol),
                    product: match p.product.as_str() {
                        "CNC" => Product::Cnc,
                        "NRML" => Product::Nrml,
                        _ => Product::Mis,
                    },
                    net_quantity: p.quantity,
                    average_price: p.average_price,
                    realized_pnl: p.realised,
                })
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    #[test]
    fn sl_order_form() {
        let req = OrderRequest {
            instrument: InstrumentKey::new(Exchange::Nse, "SBIN"),
            side: Side::Sell,
            quantity: 10,
            order_type: OrderType::StopLoss,
            product: Product::Mis,
            price: Some(dec!(780)),
            trigger_price: Some(dec!(781)),
            validity: Validity::Day,
            tag: Some("a-very-long-strategy-tag-name".into()),
        };
        let f = order_form(&req);
        let get = |k| f.iter().find(|(key, _)| *key == k).map(|(_, v)| v.as_str());
        assert_eq!(get("order_type"), Some("SL"));
        assert_eq!(get("trigger_price"), Some("781"));
        assert_eq!(get("market_protection"), None);
        assert_eq!(get("tag").map(str::len), Some(20));
    }

    #[test]
    fn market_order_gets_protection() {
        let req = OrderRequest {
            instrument: InstrumentKey::new(Exchange::Nse, "SBIN"),
            side: Side::Buy,
            quantity: 1,
            order_type: OrderType::Market,
            product: Product::Cnc,
            price: None,
            trigger_price: None,
            validity: Validity::Day,
            tag: None,
        };
        assert!(
            order_form(&req)
                .iter()
                .any(|(k, v)| *k == "market_protection" && v == "-1")
        );
    }
}
