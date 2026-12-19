//! Dhan adapter (DhanHQ API v2).
//!
//! Field names and value mappings follow OpenAlgo's Dhan plugin
//! (`broker/dhan/mapping/transform_data.py`, AGPL-3.0, (c) Rajandran R /
//! marketcalls). See NOTICE.

use async_trait::async_trait;
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderValue};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use td_broker::{BrokerError, BrokerResult, ExecutionBroker, SymbolMap};
use td_core::*;

pub const LIVE_URL: &str = "https://api.dhan.co";
/// Closed test environment for order flows. Not a paper-trading simulator.
pub const SANDBOX_URL: &str = "https://sandbox.dhan.co";

pub struct DhanConfig {
    pub client_id: String,
    pub access_token: String,
    pub sandbox: bool,
}

pub struct Dhan {
    cfg: DhanConfig,
    http: reqwest::Client,
    /// `NSE:INFY` -> Dhan `securityId`, from Dhan's scrip master CSV.
    symbols: Arc<dyn SymbolMap>,
}

impl Dhan {
    pub fn new(cfg: DhanConfig, symbols: Arc<dyn SymbolMap>) -> Self {
        Self {
            cfg,
            http: reqwest::Client::new(),
            symbols,
        }
    }

    fn url(&self, path: &str) -> String {
        let base = if self.cfg.sandbox {
            SANDBOX_URL
        } else {
            LIVE_URL
        };
        format!("{base}{path}")
    }

    fn headers(&self) -> BrokerResult<HeaderMap> {
        let mut h = HeaderMap::new();
        let val =
            |s: &str| HeaderValue::from_str(s).map_err(|e| BrokerError::Decode(e.to_string()));
        h.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        h.insert("access-token", val(&self.cfg.access_token)?);
        h.insert("client-id", val(&self.cfg.client_id)?);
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
            200..=299 => Ok(body),
            401 | 403 => Err(BrokerError::Unauthorized),
            429 => Err(BrokerError::RateLimited),
            _ => Err(BrokerError::Rejected(body.to_string())),
        }
    }
}

pub fn exchange_segment(ex: Exchange) -> &'static str {
    match ex {
        Exchange::Nse => "NSE_EQ",
        Exchange::Bse => "BSE_EQ",
        Exchange::Nfo => "NSE_FNO",
        Exchange::Bfo => "BSE_FNO",
        Exchange::Cds => "NSE_CURRENCY",
        Exchange::Bcd => "BSE_CURRENCY",
        Exchange::Mcx => "MCX_COMM",
    }
}

pub fn exchange_from_segment(seg: &str) -> Option<Exchange> {
    Some(match seg {
        "NSE_EQ" => Exchange::Nse,
        "BSE_EQ" => Exchange::Bse,
        "NSE_FNO" => Exchange::Nfo,
        "BSE_FNO" => Exchange::Bfo,
        "NSE_CURRENCY" => Exchange::Cds,
        "BSE_CURRENCY" => Exchange::Bcd,
        "MCX_COMM" => Exchange::Mcx,
        _ => return None,
    })
}

pub fn product_type(p: Product) -> &'static str {
    match p {
        Product::Cnc => "CNC",
        Product::Mis => "INTRADAY",
        Product::Nrml => "MARGIN",
    }
}

fn product_from_dhan(s: &str) -> Product {
    match s {
        "CNC" => Product::Cnc,
        "MARGIN" => Product::Nrml,
        _ => Product::Mis,
    }
}

pub fn order_type(t: OrderType) -> &'static str {
    match t {
        OrderType::Market => "MARKET",
        OrderType::Limit => "LIMIT",
        OrderType::StopLoss => "STOP_LOSS",
        OrderType::StopLossMarket => "STOP_LOSS_MARKET",
    }
}

/// Builds the body for `POST /v2/orders`.
pub fn order_payload(req: &OrderRequest, client_id: &str, security_id: &str) -> Value {
    let mut body = json!({
        "dhanClientId": client_id,
        "transactionType": match req.side { Side::Buy => "BUY", Side::Sell => "SELL" },
        "exchangeSegment": exchange_segment(req.instrument.exchange),
        "productType": product_type(req.product),
        "orderType": order_type(req.order_type),
        "validity": match req.validity { Validity::Day => "DAY", Validity::Ioc => "IOC" },
        "securityId": security_id,
        "quantity": req.quantity,
    });
    if matches!(req.order_type, OrderType::Limit | OrderType::StopLoss) {
        body["price"] = json!(req.price.unwrap_or_default());
    }
    if matches!(
        req.order_type,
        OrderType::StopLoss | OrderType::StopLossMarket
    ) {
        body["triggerPrice"] = json!(req.trigger_price.unwrap_or_default());
    }
    if let Some(tag) = &req.tag {
        body["correlationId"] = json!(tag);
    }
    body
}

fn status_from_dhan(s: &str) -> OrderStatus {
    match s {
        "TRADED" => OrderStatus::Complete,
        "PENDING" | "TRANSIT" | "PART_TRADED" => OrderStatus::Open,
        "CANCELLED" => OrderStatus::Cancelled,
        "REJECTED" => OrderStatus::Rejected,
        _ => OrderStatus::Unknown,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DhanOrder {
    order_id: String,
    order_status: String,
    trading_symbol: Option<String>,
    exchange_segment: String,
    transaction_type: String,
    quantity: u32,
    #[serde(default)]
    traded_quantity: u32,
    traded_price: Option<Decimal>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DhanPosition {
    trading_symbol: String,
    exchange_segment: String,
    product_type: String,
    net_qty: i64,
    #[serde(default)]
    cost_price: Decimal,
    #[serde(default)]
    realized_profit: Decimal,
}

fn decode<T: serde::de::DeserializeOwned>(v: Value) -> BrokerResult<T> {
    serde_json::from_value(v).map_err(|e| BrokerError::Decode(e.to_string()))
}

#[async_trait]
impl ExecutionBroker for Dhan {
    fn id(&self) -> &'static str {
        if self.cfg.sandbox {
            "dhan_sandbox"
        } else {
            "dhan"
        }
    }

    async fn place_order(&self, req: &OrderRequest) -> BrokerResult<OrderId> {
        req.validate().map_err(BrokerError::Rejected)?;
        let sec_id = self
            .symbols
            .broker_symbol(&req.instrument)
            .ok_or_else(|| BrokerError::UnknownInstrument(req.instrument.clone()))?;
        let body = order_payload(req, &self.cfg.client_id, &sec_id);
        let resp = self
            .send(self.http.post(self.url("/v2/orders")).json(&body))
            .await?;
        resp["orderId"]
            .as_str()
            .map(|s| OrderId(s.to_owned()))
            .ok_or_else(|| BrokerError::Decode(resp.to_string()))
    }

    async fn cancel_order(&self, id: &OrderId) -> BrokerResult<()> {
        self.send(self.http.delete(self.url(&format!("/v2/orders/{id}"))))
            .await?;
        Ok(())
    }

    async fn orders(&self) -> BrokerResult<Vec<Order>> {
        let rows: Vec<DhanOrder> = decode(self.send(self.http.get(self.url("/v2/orders"))).await?)?;
        Ok(rows
            .into_iter()
            .filter_map(|o| {
                let exchange = exchange_from_segment(&o.exchange_segment)?;
                Some(Order {
                    id: OrderId(o.order_id),
                    instrument: InstrumentKey::new(exchange, o.trading_symbol.unwrap_or_default()),
                    side: if o.transaction_type == "SELL" {
                        Side::Sell
                    } else {
                        Side::Buy
                    },
                    quantity: o.quantity,
                    filled_quantity: o.traded_quantity,
                    average_price: o.traded_price,
                    status: status_from_dhan(&o.order_status),
                })
            })
            .collect())
    }

    async fn positions(&self) -> BrokerResult<Vec<Position>> {
        let rows: Vec<DhanPosition> =
            decode(self.send(self.http.get(self.url("/v2/positions"))).await?)?;
        Ok(rows
            .into_iter()
            .filter_map(|p| {
                Some(Position {
                    instrument: InstrumentKey::new(
                        exchange_from_segment(&p.exchange_segment)?,
                        p.trading_symbol,
                    ),
                    product: product_from_dhan(&p.product_type),
                    net_quantity: p.net_qty,
                    average_price: p.cost_price,
                    realized_pnl: p.realized_profit,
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
    fn limit_order_payload_matches_dhan_v2() {
        let req = OrderRequest {
            instrument: InstrumentKey::new(Exchange::Nse, "INFY"),
            side: Side::Buy,
            quantity: 5,
            order_type: OrderType::Limit,
            product: Product::Mis,
            price: Some(dec!(1501.5)),
            trigger_price: None,
            validity: Validity::Day,
            tag: Some("ema-cross".into()),
        };
        let body = order_payload(&req, "1000000001", "1594");
        assert_eq!(body["exchangeSegment"], "NSE_EQ");
        assert_eq!(body["productType"], "INTRADAY");
        assert_eq!(body["orderType"], "LIMIT");
        assert_eq!(body["securityId"], "1594");
        assert_eq!(body["price"], "1501.5");
        assert!(body.get("triggerPrice").is_none());
        assert_eq!(body["correlationId"], "ema-cross");
    }

    #[test]
    fn market_order_has_no_price() {
        let req = OrderRequest {
            instrument: InstrumentKey::new(Exchange::Nfo, "NIFTY26DECFUT"),
            side: Side::Sell,
            quantity: 75,
            order_type: OrderType::Market,
            product: Product::Nrml,
            price: None,
            trigger_price: None,
            validity: Validity::Day,
            tag: None,
        };
        let body = order_payload(&req, "1", "35000");
        assert_eq!(body["exchangeSegment"], "NSE_FNO");
        assert_eq!(body["productType"], "MARGIN");
        assert!(body.get("price").is_none());
    }

    #[test]
    fn segment_round_trip() {
        for ex in [
            Exchange::Nse,
            Exchange::Bse,
            Exchange::Nfo,
            Exchange::Bfo,
            Exchange::Cds,
            Exchange::Bcd,
            Exchange::Mcx,
        ] {
            assert_eq!(exchange_from_segment(exchange_segment(ex)), Some(ex));
        }
    }
}
