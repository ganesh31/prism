//! `POST /api/v1/modifyorder` and `/cancelorder`, `GET /api/v1/tradebook`
//! (docs/SPEC.md, Engine API), and what every order request shares: its body and its quantity.

use crate::{AppState, Shared, authorized, error, oms_error, unauthorized};
use axum::Json;
use axum::extract::{State, rejection::JsonRejection};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use prism_core::{BrokerOrderId, Exchange, OrderExpect, OrderModify, OrderType, Product, Side};
use rust_decimal::{Decimal, prelude::ToPrimitive};
use serde::de::{DeserializeOwned, Error};
use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;
use serde_json::{Value, json};

pub type Answer = (StatusCode, Json<Value>);
/// A request's body as it was sent: a `Value` would hold its numbers as `f64`.
pub type Body = Result<Json<Box<RawValue>>, JsonRejection>;

pub fn invalid(message: impl ToString) -> Answer {
    error(StatusCode::BAD_REQUEST, "invalid_request", message)
}

/// The body of an authorized request. The key is looked for before the
/// fields are, so a wrong field is never reported as a wrong key; a body
/// that is not JSON needs the key in the header.
pub fn read_body<T: DeserializeOwned>(
    st: &AppState,
    headers: &HeaderMap,
    body: Body,
) -> Result<T, Answer> {
    #[derive(Deserialize)]
    struct Key {
        apikey: Option<Value>,
    }
    let sent = body.as_ref().ok().map(|Json(body)| body.get());
    let key = sent.and_then(|body| serde_json::from_str::<Key>(body).ok()?.apikey);
    if !authorized(st, headers, key.as_ref().and_then(Value::as_str)) {
        return Err(unauthorized());
    }
    let Json(body) = body.map_err(|e| invalid(e.body_text()))?;
    serde_json::from_str(body.get()).map_err(invalid)
}

/// A JSON number or a string, as a decimal. A number is read from its text
/// and never becomes an `f64`; one a decimal cannot hold exactly is refused.
/// Only for fields of a [`read_body`] body, which still has that text.
pub fn number<'de, D: Deserializer<'de>>(from: D) -> Result<Decimal, D::Error> {
    required(&Box::<RawValue>::deserialize(from)?).map_err(D::Error::custom)
}

/// As [`number`]; `None` for `null`.
pub fn number_or_null<'de, D: Deserializer<'de>>(from: D) -> Result<Option<Decimal>, D::Error> {
    match Box::<RawValue>::deserialize(from)? {
        given if given.get() == "null" => Ok(None),
        given => required(&given).map(Some).map_err(D::Error::custom),
    }
}

/// As [`number`]; `None` for `null` and for `""`, which webhook templates
/// send for a price that does not apply.
pub fn number_or_empty<'de, D: Deserializer<'de>>(from: D) -> Result<Option<Decimal>, D::Error> {
    match Box::<RawValue>::deserialize(from)? {
        given if matches!(given.get(), "null" | "\"\"") => Ok(None),
        given => required(&given).map(Some).map_err(D::Error::custom),
    }
}

fn required(given: &RawValue) -> Result<Decimal, &'static str> {
    let string = serde_json::from_str::<String>(given.get()).ok();
    exact(string.as_deref().unwrap_or(given.get())).ok_or("expected a number, or one as a string")
}

/// `None` unless a decimal holds `text` to its last digit.
/// `Decimal::from_scientific` would round the part before the `e`.
fn exact(text: &str) -> Option<Decimal> {
    let Some((digits, power)) = text.split_once(['e', 'E']) else {
        return Decimal::from_str_exact(text).ok();
    };
    let mut value = Decimal::from_str_exact(digits).ok()?.normalize();
    let scale = i64::from(value.scale()) - i64::from(power.parse::<i32>().ok()?);
    // Below zero, the power leaves zeros to add to a whole number.
    value.set_scale(scale.max(0).try_into().ok()?).ok()?;
    let zeros = u32::try_from((-scale).max(0)).ok()?;
    let zeros = Decimal::try_from_i128_with_scale(10_i128.checked_pow(zeros)?, 0).ok()?;
    value.checked_mul(zeros)
}

/// An order quantity: a whole number above zero.
pub fn whole(quantity: Decimal) -> Option<u32> {
    let whole = quantity.fract().is_zero().then(|| quantity.to_u32())?;
    whole.filter(|&q| q > 0)
}

pub fn part_quantity() -> Answer {
    invalid("quantity must be a positive whole number")
}

/// The answer of a modify or a cancel, as OpenAlgo's plus the broker.
fn changed(broker: &str, orderid: &BrokerOrderId) -> Answer {
    let body = json!({ "status": "success", "broker": broker, "orderid": orderid });
    (StatusCode::OK, Json(body))
}

/// OpenAlgo's `/api/v1/modifyorder` body plus `broker`. What cannot change
/// is optional, and refused if it differs from the order.
#[derive(Deserialize)]
pub struct ModifyBody {
    orderid: BrokerOrderId,
    broker: String,
    symbol: Option<String>,
    exchange: Option<Exchange>,
    action: Option<Side>,
    product: Option<Product>,
    pricetype: Option<OrderType>,
    #[serde(default, deserialize_with = "number_or_empty")]
    quantity: Option<Decimal>,
    #[serde(default, deserialize_with = "number_or_empty")]
    price: Option<Decimal>,
    #[serde(default, deserialize_with = "number_or_empty")]
    trigger_price: Option<Decimal>,
    #[serde(default, deserialize_with = "number_or_empty")]
    disclosed_quantity: Option<Decimal>,
}

pub async fn modify(State(st): State<Shared>, headers: HeaderMap, body: Body) -> impl IntoResponse {
    let b: ModifyBody = match read_body(&st, &headers, body) {
        Ok(b) => b,
        Err(refused) => return refused,
    };
    if b.disclosed_quantity.is_some_and(|q| !q.is_zero()) {
        return invalid("disclosed_quantity is not supported");
    }
    let quantity = match b.quantity.map(whole) {
        Some(None) => return part_quantity(),
        given => given.flatten(),
    };
    let change = OrderModify {
        price: b.price,
        trigger_price: b.trigger_price,
        quantity,
        expect: OrderExpect {
            symbol: b.symbol,
            exchange: b.exchange,
            side: b.action,
            product: b.product,
            order_type: b.pricetype,
        },
    };
    match st.oms.modify(&b.broker, &b.orderid, &change).await {
        Ok(_) => changed(&b.broker, &b.orderid),
        Err(e) => oms_error(e),
    }
}

/// OpenAlgo's `/api/v1/cancelorder` body plus `broker`.
#[derive(Deserialize)]
pub struct CancelBody {
    orderid: BrokerOrderId,
    broker: String,
}

pub async fn cancel(State(st): State<Shared>, headers: HeaderMap, body: Body) -> impl IntoResponse {
    let b: CancelBody = match read_body(&st, &headers, body) {
        Ok(b) => b,
        Err(refused) => return refused,
    };
    match st.oms.cancel(&b.broker, &b.orderid).await {
        Ok(()) => changed(&b.broker, &b.orderid),
        Err(e) => oms_error(e),
    }
}

pub async fn trade_book(State(st): State<Shared>, headers: HeaderMap) -> impl IntoResponse {
    if !authorized(&st, &headers, None) {
        return unauthorized();
    }
    match st.oms.trades().await {
        Ok(book) => {
            let body = json!({ "status": "success", "broker": book.broker, "data": book.rows });
            (StatusCode::OK, Json(body))
        }
        Err(e) => oms_error(e),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::tests::state;
    use axum::body::{Body as Sent, to_bytes};
    use axum::extract::{FromRequest, Request};
    use rust_decimal_macros::dec;
    use std::sync::Arc;

    /// What axum makes of `body` before a handler sees it.
    pub async fn parsed(body: impl ToString) -> super::Body {
        let request = Request::post("/")
            .header("content-type", "application/json")
            .body(Sent::from(body.to_string()))
            .unwrap();
        Json::from_request(request, &()).await
    }

    pub async fn read(answer: impl IntoResponse) -> (u16, Value) {
        let answer = answer.into_response();
        let status = answer.status().as_u16();
        let bytes = to_bytes(answer.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    pub fn keyed(key: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", key.parse().unwrap());
        headers
    }

    async fn place(st: &Shared, body: impl ToString) -> (u16, Value) {
        let body = parsed(body).await;
        read(crate::place_order(State(st.clone()), HeaderMap::new(), body).await).await
    }

    async fn modify_with(st: &Shared, body: impl ToString) -> (u16, Value) {
        let body = parsed(body).await;
        read(modify(State(st.clone()), HeaderMap::new(), body).await).await
    }

    async fn cancel_with(st: &Shared, body: impl ToString) -> (u16, Value) {
        let body = parsed(body).await;
        read(cancel(State(st.clone()), HeaderMap::new(), body).await).await
    }

    /// OpenAlgo's documented bodies, with `changes` on top.
    fn openalgo(changes: Value) -> Value {
        let mut body = json!({
            "apikey": "key",
            "strategy": "Python",
            "symbol": "YESBANK",
            "action": "BUY",
            "exchange": "NSE",
            "pricetype": "LIMIT",
            "product": "CNC",
            "quantity": 1,
            "price": 16.5,
            "trigger_price": 0,
            "disclosed_quantity": 0
        });
        for (k, v) in changes.as_object().unwrap() {
            body[k] = v.clone();
        }
        body
    }

    /// An engine with one open order, and that order's id.
    async fn with_order() -> (Shared, String) {
        let st = Arc::new(state("key"));
        let (status, placed) = place(&st, openalgo(json!({}))).await;
        assert_eq!(status, 200, "{placed}");
        (st, placed["orderid"].as_str().unwrap().to_owned())
    }

    async fn the_order(st: &Shared) -> prism_core::BrokerOrder {
        let mut rows = st.oms.orders().await.unwrap().rows;
        assert_eq!(rows.len(), 1);
        rows.remove(0).order
    }

    #[test]
    fn whole_quantities_only() {
        assert_eq!(whole(dec!(10)), Some(10));
        assert_eq!(whole(dec!(10.0)), Some(10));
        for bad in [dec!(10.5), dec!(0), dec!(-1), dec!(4294967296)] {
            assert_eq!(whole(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_number_is_read_exactly_or_refused() {
        for (sent, expected) in [
            ("16.5", Some(dec!(16.5))),
            ("0.1", Some(dec!(0.1))),
            ("1e16", Some(dec!(10000000000000000))),
            // An `f64` holds neither.
            ("10.000000000000001", Some(dec!(10.000000000000001))),
            ("9007199254740992.5", Some(dec!(9007199254740992.5))),
            ("\"16.50\"", Some(dec!(16.50))),
            ("\"1e2\"", Some(dec!(100))),
            // More digits than a decimal holds.
            ("10.00000000000000000000000000000001", None),
            ("\"10.00000000000000000000000000000001\"", None),
            ("10.00000000000000000000000000000001e0", None),
            ("1.5e-28", None),
            ("1e-28", Some(Decimal::new(1, 28))),
            ("1.05E+1", Some(dec!(10.5))),
            ("1e40", None),
            ("-2.50e2", Some(dec!(-250))),
            ("1e99999999999", None),
            ("100000000000000000000000000001e-1", None),
            ("\"\"", None),
            ("null", None),
            ("true", None),
            ("[1]", None),
            ("\"ten\"", None),
        ] {
            let read = number(&mut serde_json::Deserializer::from_str(sent)).ok();
            assert_eq!(read, expected, "{sent}");
        }
    }

    #[tokio::test]
    async fn a_quantity_only_just_not_whole_is_refused() {
        let st = Arc::new(state("key"));
        let body = openalgo(json!({ "quantity": "Q" })).to_string();
        let body = body.replace("\"Q\"", "10.000000000000001");
        let (status, answer) = place(&st, body).await;
        assert_eq!((status, &answer["code"]), (400, &json!("invalid_request")));
        assert!(answer["message"].as_str().unwrap().contains("whole number"));
    }

    #[tokio::test]
    async fn an_empty_price_does_not_apply() {
        let st = Arc::new(state("key"));
        let body = openalgo(json!({ "price": "16.5", "trigger_price": "" }));
        let (status, placed) = place(&st, body).await;
        assert_eq!(status, 200, "{placed}");
        let change = json!({
            "apikey": "key", "orderid": placed["orderid"], "broker": "paper",
            "price": 17, "trigger_price": "", "quantity": null
        });
        let (status, body) = modify_with(&st, change).await;
        assert_eq!(status, 200, "{body}");
        let request = the_order(&st).await.request;
        assert_eq!((request.price, request.quantity), (Some(dec!(17)), 1));
        let (status, _) = place(&st, openalgo(json!({ "quantity": "" }))).await;
        assert_eq!(status, 400);
    }

    #[tokio::test]
    async fn an_openalgo_body_places_modifies_and_cancels() {
        let (st, id) = with_order().await;
        assert_eq!(the_order(&st).await.request.price, Some(dec!(16.5)));

        let change = json!({ "orderid": id, "broker": "paper", "price": 16.75, "quantity": 2 });
        let (status, body) = modify_with(&st, openalgo(change)).await;
        assert_eq!(status, 200, "{body}");
        let same = json!({ "status": "success", "broker": "paper", "orderid": id });
        assert_eq!(body, same);
        let order = the_order(&st).await;
        assert_eq!(order.request.price, Some(dec!(16.75)));
        assert_eq!(order.request.quantity, 2);

        let body =
            json!({ "apikey": "key", "orderid": id, "strategy": "Python", "broker": "paper" });
        assert_eq!(cancel_with(&st, body).await, (200, same));
        let status = the_order(&st).await.status;
        assert_eq!(status, prism_core::OrderStatus::Cancelled);
    }

    #[tokio::test]
    async fn strings_still_work_and_a_price_alone_is_enough() {
        let (st, id) = with_order().await;
        let body = json!({ "apikey": "key", "orderid": id, "broker": "paper", "price": "16.75" });
        assert_eq!(modify_with(&st, body).await.0, 200);
        let order = the_order(&st).await;
        assert_eq!(order.request.price, Some(dec!(16.75)));
        assert_eq!(order.request.quantity, 1);
    }

    #[tokio::test]
    async fn a_lowercase_action_works_as_in_openalgo() {
        let st = Arc::new(state("key"));
        for action in ["buy", "sell"] {
            let (status, body) = place(&st, openalgo(json!({ "action": action }))).await;
            let refused = status == 400 && body["code"] == "invalid_request";
            assert!(!refused, "{action}: {body}");
        }
        let id = st.oms.orders().await.unwrap().rows[0].order.clone();
        assert_eq!(id.request.side, Side::Buy);
        let change = json!({ "orderid": id.broker_order_id, "broker": "paper", "action": "buy" });
        assert_eq!(modify_with(&st, openalgo(change)).await.0, 200);
    }

    #[tokio::test]
    async fn a_part_quantity_is_refused() {
        let (st, id) = with_order().await;
        let (status, body) = place(&st, openalgo(json!({ "quantity": 10.5 }))).await;
        assert_eq!((status, &body["code"]), (400, &json!("invalid_request")));
        let change = json!({ "orderid": id, "broker": "paper", "quantity": "10.5" });
        let (status, body) = modify_with(&st, openalgo(change)).await;
        assert_eq!((status, &body["code"]), (400, &json!("invalid_request")));
        assert_eq!(the_order(&st).await.request.quantity, 1);
    }

    #[tokio::test]
    async fn what_cannot_change_is_refused() {
        let (st, id) = with_order().await;
        for change in [
            json!({ "pricetype": "MARKET" }),
            json!({ "symbol": "INFY" }),
            json!({ "disclosed_quantity": 1 }),
        ] {
            let mut body = openalgo(change.clone());
            body["orderid"] = json!(id);
            body["broker"] = json!("paper");
            body["price"] = json!(17);
            let (status, answer) = modify_with(&st, body).await;
            let code = &answer["code"];
            assert_eq!((status, code), (400, &json!("invalid_request")), "{change}");
        }
        assert_eq!(the_order(&st).await.request.price, Some(dec!(16.5)));
    }

    #[tokio::test]
    async fn modify_and_cancel_name_their_broker() {
        let (st, id) = with_order().await;
        let body = |id: &str, broker: Option<&str>| json!({ "apikey": "key", "orderid": id, "broker": broker, "price": 17 });
        for (sent, status, code) in [
            (body(&id, Some("dhan_sandbox")), 409, "broker_not_active"),
            (body(&id, None), 400, "invalid_request"),
            (body("nope", Some("paper")), 404, "order_not_found"),
        ] {
            let (s, b) = modify_with(&st, &sent).await;
            assert_eq!((s, &b["code"]), (status, &json!(code)), "modify {sent}");
            let (s, b) = cancel_with(&st, &sent).await;
            assert_eq!((s, &b["code"]), (status, &json!(code)), "cancel {sent}");
        }
        assert_eq!(cancel_with(&st, body(&id, Some("paper"))).await.0, 200);
        let (status, again) = cancel_with(&st, body(&id, Some("paper"))).await;
        assert_eq!((status, &again["code"]), (409, &json!("order_not_open")));
    }

    #[tokio::test]
    async fn a_cancel_works_while_halted() {
        let (st, id) = with_order().await;
        st.oms.halt();
        let body = json!({ "apikey": "key", "orderid": id, "broker": "paper", "price": 17 });
        let (status, refused) = modify_with(&st, &body).await;
        assert_eq!((status, &refused["code"]), (503, &json!("kill_switch")));
        assert_eq!(cancel_with(&st, &body).await.0, 200);
    }

    #[tokio::test]
    async fn unreadable_bodies_are_json_errors() {
        let st = Arc::new(state("key"));
        for (key, status, code) in [
            ("wrong", 401, "invalid_api_key"),
            ("key", 400, "invalid_request"),
        ] {
            let (s, h) = (|| State(st.clone()), || keyed(key));
            let broken = "{ \"apikey\": ";
            let answers = [
                read(crate::place_order(s(), h(), parsed(broken).await).await).await,
                read(modify(s(), h(), parsed(broken).await).await).await,
                read(cancel(s(), h(), parsed(broken).await).await).await,
                read(crate::kill_switch(s(), h(), parsed(broken).await).await).await,
            ];
            for (i, (got, body)) in answers.into_iter().enumerate() {
                assert_eq!((got, &body["code"]), (status, &json!(code)), "{i}");
                assert_eq!(body["status"], "error");
            }
        }
        assert!(!st.oms.is_halted());
    }

    #[tokio::test]
    async fn an_unfilled_order_is_not_in_the_trade_book() {
        let (st, _) = with_order().await;
        let book = |key| trade_book(State(st.clone()), keyed(key));
        assert_eq!(read(book("wrong").await).await.0, 401);
        let empty = json!({ "status": "success", "broker": "paper", "data": [] });
        assert_eq!(read(book("key").await).await, (200, empty));
    }

    #[tokio::test]
    async fn a_wrong_key_in_the_body_is_refused() {
        let (st, id) = with_order().await;
        let body = json!({ "apikey": "wrong", "orderid": id, "broker": "paper", "price": 17 });
        assert_eq!(modify_with(&st, &body).await.0, 401);
        assert_eq!(cancel_with(&st, &body).await.0, 401);
    }
}
