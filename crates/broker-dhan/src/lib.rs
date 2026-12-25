//! Dhan sandbox adapter (DhanHQ API v2).
//!
//! Sandbox only: the MVP places no live orders, so this crate knows no live
//! Dhan URL and has no switch to one (see docs/adr/0003). The request
//! mapping matches live Dhan, so Phase 2 adds a URL, not a new adapter.
//!
//! Field names and value mappings follow OpenAlgo's Dhan plugins
//! (`broker/dhan/mapping/transform_data.py` and
//! `broker/dhan_sandbox/mapping/transform_data.py`, AGPL-3.0, (c) Rajandran R
//! / marketcalls). See NOTICE for the commits used.

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use prism_broker::{
    BrokerError, BrokerPlugin, BrokerResult, Capabilities, ExecutionBroker, SessionFlag,
    SessionStatus, SymbolMap,
};
use prism_core::*;
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderValue};
use rust_decimal::Decimal;
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::broadcast;

/// Closed test environment for order flows. Not a paper-trading simulator.
pub const SANDBOX_URL: &str = "https://sandbox.dhan.co";

pub const DHAN_SANDBOX_ID: &str = "dhan_sandbox";

/// Sandbox credentials from the keychain. `Debug` never shows them.
#[derive(Debug)]
pub struct DhanConfig {
    pub client_id: SecretString,
    pub access_token: SecretString,
}

pub struct Dhan {
    cfg: DhanConfig,
    http: reqwest::Client,
    /// `NSE:INFY` -> Dhan `securityId`, from the symbol master.
    symbols: Arc<dyn SymbolMap>,
    session: SessionFlag,
    /// Fed by order-book polling once P-14 adds it; the sandbox has no push.
    updates: broadcast::Sender<OrderUpdate>,
}

impl Dhan {
    pub fn new(cfg: DhanConfig, symbols: Arc<dyn SymbolMap>, session: SessionFlag) -> Self {
        Self {
            cfg,
            http: reqwest::Client::new(),
            symbols,
            session,
            updates: broadcast::channel(1024).0,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{SANDBOX_URL}{path}")
    }

    fn headers(&self) -> BrokerResult<HeaderMap> {
        let mut h = HeaderMap::new();
        let val =
            |s: &str| HeaderValue::from_str(s).map_err(|e| BrokerError::Decode(e.to_string()));
        h.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        let mut token = val(self.cfg.access_token.expose_secret())?;
        token.set_sensitive(true);
        h.insert("access-token", token);
        h.insert("client-id", val(self.cfg.client_id.expose_secret())?);
        Ok(h)
    }

    async fn send(&self, req: reqwest::RequestBuilder) -> BrokerResult<Value> {
        let (status, body) = self.send_raw(req).await?;
        read_response(status, body)
    }

    /// The HTTP status and body; only a failure to get an answer is an
    /// error here.
    async fn send_raw(&self, req: reqwest::RequestBuilder) -> BrokerResult<(u16, Value)> {
        let resp = req
            .headers(self.headers()?)
            .send()
            .await
            .map_err(|e| BrokerError::Network(e.to_string()))?;
        let status = resp.status().as_u16();
        // Before the body, which a caller's deadline may cut off.
        self.note_session(status);
        Ok((status, resp.json().await.unwrap_or(Value::Null)))
    }

    fn note_session(&self, status: u16) {
        if matches!(status, 401 | 403) {
            self.session.set(SessionStatus::Expired);
        }
    }
}

/// How a Dhan answer is read. A server error (5xx) is a `Network` error,
/// not a rejection: the request may still have taken effect.
pub fn read_response(status: u16, body: Value) -> BrokerResult<Value> {
    match status {
        200..=299 => Ok(body),
        401 | 403 => Err(BrokerError::Unauthorized),
        429 => Err(BrokerError::RateLimited),
        500..=599 => Err(BrokerError::Network(format!(
            "Dhan server error {status}: {body}"
        ))),
        _ => Err(BrokerError::Rejected(body.to_string())),
    }
}

/// Reads the answer to a lookup by tag. Only a 200 with an empty list, or a
/// 404, proves Dhan holds no such order; any other answer, including other
/// 2xx statuses, leaves it unknown, so the caller must not place the order
/// again.
pub fn read_lookup(status: u16, body: Value) -> BrokerResult<Option<BrokerOrder>> {
    match status {
        200 => decode_order_by_correlation(body),
        404 => Ok(None),
        401 | 403 => Err(BrokerError::Unauthorized),
        429 => Err(BrokerError::RateLimited),
        _ => Err(BrokerError::Network(format!(
            "lookup by tag answered {status}: {body}"
        ))),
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
        Exchange::NseIndex => "IDX_I",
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

/// Prism's order tag as a Dhan `correlationId`: the UUID's 16 bytes in
/// base64url, 22 characters, inside Dhan's 30-character limit and its
/// `a-zA-Z0-9-_` alphabet.
pub fn correlation_id(tag: &OrderTag) -> String {
    URL_SAFE_NO_PAD.encode(tag.0.as_bytes())
}

/// The reverse of [`correlation_id`]; `None` for orders placed outside
/// Prism.
pub fn tag_from_correlation(s: &str) -> Option<OrderTag> {
    let bytes: [u8; 16] = URL_SAFE_NO_PAD.decode(s).ok()?.try_into().ok()?;
    Some(OrderTag(uuid::Uuid::from_bytes(bytes)))
}

/// Builds the body for `POST /v2/orders`.
pub fn order_payload(
    req: &OrderRequest,
    client_id: &str,
    security_id: &str,
    tag: &OrderTag,
) -> Value {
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
    body["correlationId"] = json!(correlation_id(tag));
    body
}

/// Builds the body for `PUT /v2/orders/{order-id}`. Ported from OpenAlgo's
/// `broker/dhan_sandbox/mapping/transform_data.py::transform_modify_order_data`.
pub fn modify_payload(id: &BrokerOrderId, updated: &OrderRequest, client_id: &str) -> Value {
    let mut body = json!({
        "dhanClientId": client_id,
        "orderId": id.0,
        "orderType": order_type(updated.order_type),
        "quantity": updated.quantity,
        "validity": match updated.validity { Validity::Day => "DAY", Validity::Ioc => "IOC" },
    });
    if matches!(updated.order_type, OrderType::Limit | OrderType::StopLoss) {
        body["price"] = json!(updated.price.unwrap_or_default());
    }
    if matches!(
        updated.order_type,
        OrderType::StopLoss | OrderType::StopLossMarket
    ) {
        body["triggerPrice"] = json!(updated.trigger_price.unwrap_or_default());
    }
    body
}

fn order_type_from_dhan(s: &str) -> Option<OrderType> {
    Some(match s {
        "MARKET" => OrderType::Market,
        "LIMIT" => OrderType::Limit,
        "STOP_LOSS" => OrderType::StopLoss,
        "STOP_LOSS_MARKET" => OrderType::StopLossMarket,
        _ => return None,
    })
}

fn status_from_dhan(s: &str) -> OrderStatus {
    match s {
        "TRADED" => OrderStatus::Complete,
        "PENDING" | "TRANSIT" | "PART_TRADED" | "MODIFIED" | "TRIGGERED" => OrderStatus::Open,
        "CANCELLED" | "EXPIRED" => OrderStatus::Cancelled,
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
    correlation_id: Option<String>,
    product_type: String,
    order_type: String,
    #[serde(default)]
    validity: Option<String>,
    #[serde(default)]
    price: Option<Decimal>,
    #[serde(default)]
    trigger_price: Option<Decimal>,
    /// Dhan's rejection or cancellation reason.
    #[serde(default)]
    oms_error_description: Option<String>,
}

impl DhanOrder {
    fn into_broker_order(self) -> Option<BrokerOrder> {
        let exchange = exchange_from_segment(&self.exchange_segment)?;
        // Dhan reports 0 for a price that does not apply.
        let nonzero = |p: Option<Decimal>| p.filter(|v| !v.is_zero());
        let status = status_from_dhan(&self.order_status);
        Some(BrokerOrder {
            broker_order_id: BrokerOrderId(self.order_id),
            tag: self
                .correlation_id
                .as_deref()
                .and_then(tag_from_correlation),
            request: OrderRequest {
                instrument: InstrumentKey::new(exchange, self.trading_symbol.unwrap_or_default()),
                side: if self.transaction_type == "SELL" {
                    Side::Sell
                } else {
                    Side::Buy
                },
                quantity: self.quantity,
                order_type: order_type_from_dhan(&self.order_type)?,
                product: product_from_dhan(&self.product_type),
                price: nonzero(self.price),
                trigger_price: nonzero(self.trigger_price),
                validity: if self.validity.as_deref() == Some("IOC") {
                    Validity::Ioc
                } else {
                    Validity::Day
                },
                strategy: None,
            },
            status,
            filled_quantity: self.traded_quantity,
            average_price: nonzero(self.traded_price),
            reason: matches!(status, OrderStatus::Rejected | OrderStatus::Cancelled)
                .then_some(self.oms_error_description)
                .flatten()
                .filter(|r| !r.is_empty()),
            // P-14 reads Dhan's `updateTime`.
            updated_at: None,
        })
    }
}

/// Decodes `GET /v2/orders/external/{correlation-id}`. Dhan's docs do not
/// say whether it returns one order or a list, so both are accepted. Only
/// an empty list proves there is no order; an empty or unreadable body, or
/// an order Prism cannot read, is an error, because an order may exist.
pub fn decode_order_by_correlation(v: Value) -> BrokerResult<Option<BrokerOrder>> {
    let rows: Vec<DhanOrder> = match v {
        Value::Null => {
            return Err(BrokerError::Decode(
                "empty or unreadable lookup answer".into(),
            ));
        }
        Value::Array(_) => decode(v)?,
        other => vec![decode(other)?],
    };
    match rows.into_iter().next() {
        None => Ok(None),
        Some(row) => row.into_broker_order().map(Some).ok_or_else(|| {
            BrokerError::Decode("an order holds this tag, but its fields are not readable".into())
        }),
    }
}

/// Decodes `GET /v2/orders`.
pub fn decode_order_book(v: Value) -> BrokerResult<Vec<BrokerOrder>> {
    let rows: Vec<DhanOrder> = decode(v)?;
    Ok(rows
        .into_iter()
        .filter_map(DhanOrder::into_broker_order)
        .collect())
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

impl Dhan {
    async fn post_order(&self, body: &Value) -> BrokerResult<BrokerOrderId> {
        let resp = self
            .send(self.http.post(self.url("/v2/orders")).json(body))
            .await?;
        resp["orderId"]
            .as_str()
            .map(|s| BrokerOrderId(s.to_owned()))
            .ok_or_else(|| BrokerError::Decode(resp.to_string()))
    }

    /// The order Dhan holds under this correlation id, if any.
    async fn order_by_correlation(&self, correlation: &str) -> BrokerResult<Option<BrokerOrder>> {
        let path = format!("/v2/orders/external/{correlation}");
        let (status, body) = self.send_raw(self.http.get(self.url(&path))).await?;
        read_lookup(status, body)
    }
}

#[async_trait]
impl ExecutionBroker for Dhan {
    fn id(&self) -> &'static str {
        DHAN_SANDBOX_ID
    }

    async fn place_order(&self, tag: &OrderTag, req: &OrderRequest) -> BrokerResult<BrokerOrderId> {
        req.validate().map_err(BrokerError::Rejected)?;
        let sec_id = self
            .symbols
            .broker_symbol(&req.instrument)
            .ok_or_else(|| BrokerError::UnknownInstrument(req.instrument.clone()))?;
        let body = order_payload(req, self.cfg.client_id.expose_secret(), &sec_id, tag);
        match self.post_order(&body).await {
            Err(BrokerError::Network(first)) => {
                // The order may have reached Dhan before the connection
                // dropped: look it up before sending it again.
                let correlation = correlation_id(tag);
                match self.order_by_correlation(&correlation).await {
                    Ok(Some(found)) => Ok(found.broker_order_id),
                    Ok(None) => {
                        // Dhan does not have it, so this is a new placement:
                        // the symbol master may have changed meanwhile.
                        still_mapped(&*self.symbols, &req.instrument, &sec_id)?;
                        tracing::warn!(tag = %tag, error = %first, "retrying order after a network error");
                        self.post_order(&body).await
                    }
                    // The lookup could not say whether the order exists: the
                    // outcome stays unknown and the order is not sent again.
                    Err(e) => Err(BrokerError::Network(format!(
                        "{first}; looking the order up by its tag failed: {e}"
                    ))),
                }
            }
            other => other,
        }
    }

    async fn modify_order(&self, id: &BrokerOrderId, updated: &OrderRequest) -> BrokerResult<()> {
        updated.validate().map_err(BrokerError::Rejected)?;
        let body = modify_payload(id, updated, self.cfg.client_id.expose_secret());
        self.send(
            self.http
                .put(self.url(&format!("/v2/orders/{id}")))
                .json(&body),
        )
        .await?;
        Ok(())
    }

    async fn cancel_order(&self, id: &BrokerOrderId) -> BrokerResult<()> {
        self.send(self.http.delete(self.url(&format!("/v2/orders/{id}"))))
            .await?;
        Ok(())
    }

    async fn orders(&self) -> BrokerResult<Vec<BrokerOrder>> {
        decode_order_book(self.send(self.http.get(self.url("/v2/orders"))).await?)
    }

    fn order_updates(&self) -> broadcast::Receiver<OrderUpdate> {
        self.updates.subscribe()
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
                    // Dhan's positions carry no price.
                    last_price: None,
                    realized_pnl: p.realized_profit,
                })
            })
            .collect())
    }
}

/// The Dhan sandbox as a plugin; it can be the active broker.
pub struct DhanPlugin {
    broker: Option<Arc<Dhan>>,
    session: SessionFlag,
}

impl DhanPlugin {
    /// `None` until the sandbox client id and token are stored (P-04).
    pub fn new(cfg: Option<DhanConfig>, symbols: Arc<dyn SymbolMap>) -> Self {
        let session = SessionFlag::new(if cfg.is_some() {
            SessionStatus::LoggedIn
        } else {
            SessionStatus::NotSetUp
        });
        let broker = cfg.map(|cfg| Arc::new(Dhan::new(cfg, symbols, session.clone())));
        Self { broker, session }
    }
}

impl BrokerPlugin for DhanPlugin {
    fn id(&self) -> &'static str {
        DHAN_SANDBOX_ID
    }
    fn display_name(&self) -> &'static str {
        "Dhan sandbox"
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            orders: true,
            sandbox: true,
            ..Capabilities::default()
        }
    }
    fn session_status(&self) -> SessionStatus {
        self.session.get()
    }
    fn execution(&self) -> Option<Arc<dyn ExecutionBroker>> {
        self.broker.clone().map(|b| b as Arc<dyn ExecutionBroker>)
    }
}

/// Refuses to send an order again once the symbol master no longer gives
/// the contract the security id it was first sent with.
fn still_mapped(symbols: &dyn SymbolMap, key: &InstrumentKey, sec_id: &str) -> BrokerResult<()> {
    if symbols.broker_symbol(key).as_deref() == Some(sec_id) {
        Ok(())
    } else {
        Err(BrokerError::UnknownInstrument(key.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn req(
        order_type: OrderType,
        price: Option<Decimal>,
        trigger: Option<Decimal>,
    ) -> OrderRequest {
        OrderRequest {
            instrument: InstrumentKey::new(Exchange::Nse, "INFY"),
            side: Side::Buy,
            quantity: 5,
            order_type,
            product: Product::Mis,
            price,
            trigger_price: trigger,
            validity: Validity::Day,
            strategy: Some("ema-cross".into()),
        }
    }

    #[tokio::test]
    async fn a_401_counts_even_if_its_body_never_arrives() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", server.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut socket, _) = server.accept().await.unwrap();
            let _ = socket.read(&mut [0; 4096]).await;
            let head = b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 10\r\n\r\n";
            socket.write_all(head).await.unwrap();
            std::future::pending::<()>().await;
        });
        let cfg = DhanConfig {
            client_id: SecretString::from("1"),
            access_token: SecretString::from("t"),
        };
        let session = SessionFlag::new(SessionStatus::LoggedIn);
        let ids = Arc::new(std::collections::HashMap::<InstrumentKey, String>::new());
        let dhan = Dhan::new(cfg, ids, session.clone());
        let expired = async {
            while session.get() != SessionStatus::Expired {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        };
        let limit = std::time::Duration::from_secs(10);
        tokio::select! {
            _ = dhan.send_raw(dhan.http.get(url)) => panic!("the body never arrives"),
            r = tokio::time::timeout(limit, expired) => r.unwrap(),
        }
    }

    fn fixture(name: &str) -> Value {
        let path = format!("{}/../../testdata/dhan/{name}", env!("CARGO_MANIFEST_DIR"));
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn limit_order_payload_matches_dhan_v2() {
        let id = OrderTag::new();
        let body = order_payload(
            &req(OrderType::Limit, Some(dec!(1501.5)), None),
            "1000000001",
            "1594",
            &id,
        );
        assert_eq!(body["exchangeSegment"], "NSE_EQ");
        assert_eq!(body["productType"], "INTRADAY");
        assert_eq!(body["orderType"], "LIMIT");
        assert_eq!(body["securityId"], "1594");
        assert_eq!(body["price"], "1501.5");
        assert!(body.get("triggerPrice").is_none());
        // Prism's tag, not the strategy name, is the correlation id.
        assert_eq!(body["correlationId"], correlation_id(&id));
    }

    #[test]
    fn market_order_has_no_price() {
        let mut r = req(OrderType::Market, None, None);
        r.instrument = InstrumentKey::new(Exchange::Nfo, "NIFTY26DECFUT");
        r.side = Side::Sell;
        r.product = Product::Nrml;
        let body = order_payload(&r, "1", "35000", &OrderTag::new());
        assert_eq!(body["exchangeSegment"], "NSE_FNO");
        assert_eq!(body["productType"], "MARGIN");
        assert!(body.get("price").is_none());
    }

    #[test]
    fn correlation_id_fits_dhan_and_round_trips() {
        for _ in 0..100 {
            let id = OrderTag::new();
            let c = correlation_id(&id);
            assert_eq!(c.len(), 22);
            assert!(
                c.chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
            );
            assert_eq!(tag_from_correlation(&c), Some(id));
        }
        assert_eq!(tag_from_correlation("ema-cross"), None);
        assert_eq!(tag_from_correlation(""), None);
    }

    #[test]
    fn modify_payload_for_each_order_type() {
        let id = BrokerOrderId("112111182198".into());
        let limit = modify_payload(&id, &req(OrderType::Limit, Some(dec!(1502)), None), "1");
        assert_eq!(limit["orderId"], "112111182198");
        assert_eq!(limit["dhanClientId"], "1");
        assert_eq!(limit["orderType"], "LIMIT");
        assert_eq!(limit["quantity"], 5);
        assert_eq!(limit["validity"], "DAY");
        assert_eq!(limit["price"], "1502");
        assert!(limit.get("triggerPrice").is_none());

        let sl = modify_payload(
            &id,
            &req(OrderType::StopLoss, Some(dec!(1490)), Some(dec!(1495))),
            "1",
        );
        assert_eq!(sl["orderType"], "STOP_LOSS");
        assert_eq!(sl["price"], "1490");
        assert_eq!(sl["triggerPrice"], "1495");

        let slm = modify_payload(
            &id,
            &req(OrderType::StopLossMarket, None, Some(dec!(1495))),
            "1",
        );
        assert_eq!(slm["orderType"], "STOP_LOSS_MARKET");
        assert!(slm.get("price").is_none());
        assert_eq!(slm["triggerPrice"], "1495");

        let market = modify_payload(&id, &req(OrderType::Market, None, None), "1");
        assert_eq!(market["orderType"], "MARKET");
        assert!(market.get("price").is_none());
        assert!(market.get("triggerPrice").is_none());
    }

    #[test]
    fn decodes_the_recorded_order_book() {
        let orders = decode_order_book(fixture("order_book.json")).unwrap();
        assert_eq!(orders.len(), 3);

        let ours = &orders[0];
        assert_eq!(ours.broker_order_id.0, "112111182198");
        let expected = tag_from_correlation("AZQ0kbs8dSmBXQq1K9R0vQ");
        assert!(expected.is_some());
        assert_eq!(ours.tag, expected);
        assert_eq!(ours.status, OrderStatus::Open);
        assert_eq!(ours.average_price, None);
        assert_eq!(ours.reason, None);
        // The full order comes back, so it can be modified from Prism.
        assert_eq!(
            ours.request,
            OrderRequest {
                strategy: None,
                ..req(OrderType::Limit, Some(dec!(1501.5)), None)
            }
        );

        // Placed outside Prism: no tag, shown like any other order.
        let foreign = &orders[1];
        assert_eq!(foreign.tag, None);
        assert_eq!(foreign.status, OrderStatus::Complete);
        assert_eq!(foreign.request.side, Side::Sell);
        assert_eq!(foreign.request.order_type, OrderType::Market);
        assert_eq!(foreign.request.product, Product::Nrml);
        assert_eq!(foreign.request.price, None);
        assert_eq!(foreign.filled_quantity, 75);
        assert_eq!(foreign.average_price, Some(dec!(24150.05)));

        let expired = &orders[2];
        assert_eq!(expired.status, OrderStatus::Cancelled);
        assert_eq!(expired.request.order_type, OrderType::StopLoss);
        assert_eq!(expired.request.trigger_price, Some(dec!(3990)));
        assert_eq!(
            expired.reason.as_deref(),
            Some("Order expired at end of day")
        );
    }

    #[test]
    fn only_a_404_proves_the_order_is_not_there() {
        assert_eq!(
            read_lookup(404, json!({"errorCode": "DH-905"})).unwrap(),
            None
        );
        let found = read_lookup(200, fixture("order_by_correlation.json")).unwrap();
        assert_eq!(found.unwrap().broker_order_id.0, "112111182198");
        // Anything else is inconclusive, never "not there", so no retry,
        // even a 2xx that is not 200.
        assert!(
            read_lookup(202, json!([])).is_err(),
            "only a 200 [] is a confirmed absence"
        );
        assert_eq!(read_lookup(200, json!([])).unwrap(), None);
        for status in [202, 204, 400, 500, 502, 503] {
            assert!(
                matches!(read_lookup(status, json!({})), Err(BrokerError::Network(_))),
                "{status}"
            );
        }
        assert!(matches!(
            read_lookup(401, Value::Null),
            Err(BrokerError::Unauthorized)
        ));
        assert!(matches!(
            read_lookup(429, Value::Null),
            Err(BrokerError::RateLimited)
        ));
    }

    #[test]
    fn a_server_error_is_not_a_rejection() {
        assert!(matches!(
            read_response(500, json!({})),
            Err(BrokerError::Network(_))
        ));
        assert!(matches!(
            read_response(400, json!({})),
            Err(BrokerError::Rejected(_))
        ));
        assert!(read_response(200, json!({"orderId": "1"})).is_ok());
    }

    #[test]
    fn decodes_order_by_correlation_as_object_or_list() {
        let one = fixture("order_by_correlation.json");
        let found = decode_order_by_correlation(one.clone()).unwrap().unwrap();
        assert_eq!(found.broker_order_id.0, "112111182198");
        assert_eq!(found.status, OrderStatus::Open);

        let list = decode_order_by_correlation(Value::Array(vec![one])).unwrap();
        assert_eq!(list.unwrap().broker_order_id.0, "112111182198");
        assert_eq!(decode_order_by_correlation(json!([])).unwrap(), None);
    }

    #[test]
    fn an_inconclusive_lookup_answer_is_never_not_found() {
        // Invalid JSON reaches the decoder as Null.
        assert!(read_lookup(200, Value::Null).is_err());
        assert!(read_lookup(200, json!({"unexpected": true})).is_err());
        let mut odd = fixture("order_by_correlation.json");
        odd["exchangeSegment"] = json!("NEW_SEGMENT");
        assert!(
            read_lookup(200, odd).is_err(),
            "an order Prism cannot read still exists"
        );
        let mut odd = fixture("order_by_correlation.json");
        odd["orderType"] = json!("BRACKET");
        assert!(read_lookup(200, json!([odd])).is_err());
    }

    #[test]
    fn maps_every_documented_status() {
        for (dhan, ours) in [
            ("TRANSIT", OrderStatus::Open),
            ("PENDING", OrderStatus::Open),
            ("PART_TRADED", OrderStatus::Open),
            ("MODIFIED", OrderStatus::Open),
            ("TRIGGERED", OrderStatus::Open),
            ("TRADED", OrderStatus::Complete),
            ("CANCELLED", OrderStatus::Cancelled),
            ("EXPIRED", OrderStatus::Cancelled),
            ("REJECTED", OrderStatus::Rejected),
            ("SOMETHING_NEW", OrderStatus::Unknown),
        ] {
            assert_eq!(status_from_dhan(dhan), ours, "{dhan}");
        }
    }

    #[test]
    fn plugin_is_not_set_up_without_credentials() {
        let symbols: Arc<dyn SymbolMap> = Arc::new(std::collections::HashMap::new());
        let empty = DhanPlugin::new(None, symbols.clone());
        assert_eq!(empty.session_status(), SessionStatus::NotSetUp);
        assert!(empty.execution().is_none());

        let cfg = DhanConfig {
            client_id: SecretString::from("1000000001"),
            access_token: SecretString::from("not-a-real-token"),
        };
        assert!(!format!("{cfg:?}").contains("not-a-real-token"));
        let ready = DhanPlugin::new(Some(cfg), symbols);
        assert_eq!(ready.session_status(), SessionStatus::LoggedIn);
        let caps = ready.capabilities();
        assert!(caps.orders && caps.sandbox && !caps.order_updates && !caps.live_data);
        assert_eq!(ready.execution().unwrap().id(), "dhan_sandbox");
    }

    #[test]
    fn an_order_is_not_sent_again_once_its_security_id_changed() {
        let infy = InstrumentKey::new(Exchange::Nse, "INFY");
        let map = |id: &str| std::collections::HashMap::from([(infy.clone(), id.to_owned())]);
        assert!(still_mapped(&map("1594"), &infy, "1594").is_ok());
        for symbols in [map("99999"), Default::default()] {
            assert!(matches!(
                still_mapped(&symbols, &infy, "1594"),
                Err(BrokerError::UnknownInstrument(_))
            ));
        }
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
