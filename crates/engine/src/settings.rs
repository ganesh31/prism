//! `GET` and `PUT /api/v1/settings` (docs/SPEC.md, Engine API): the risk
//! limits, the active broker and paper mode.

use crate::orders::{Answer, Body, invalid, number_or_null, read_body};
use crate::{AppState, Shared, authorized, error, unauthorized};
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use prism_oms::{ActiveBroker, ActiveError, BrokerChange, RiskLimits};
use rust_decimal::Decimal;
use serde::{Deserialize, de::IgnoredAny};
use serde_json::json;

/// The body of a `PUT`: what is left out stays as it is.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingsChange {
    /// Checked by `read_body`; named so that it is not an unknown field.
    #[serde(rename = "apikey")]
    _apikey: Option<IgnoredAny>,
    risk: Option<RiskChange>,
    broker: Option<BrokerChange>,
    /// Switch even though open orders would leave Prism's view.
    #[serde(default)]
    confirm: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RiskChange {
    max_quantity: Option<u32>,
    max_lots: Option<u32>,
    #[serde(default, deserialize_with = "number_or_null")]
    max_order_value: Option<Decimal>,
    #[serde(default, deserialize_with = "number_or_null")]
    max_futures_value: Option<Decimal>,
}

impl RiskChange {
    fn apply_to(self, now: RiskLimits) -> RiskLimits {
        RiskLimits {
            max_quantity: self.max_quantity.unwrap_or(now.max_quantity),
            max_lots: self.max_lots.unwrap_or(now.max_lots),
            max_order_value: self.max_order_value.unwrap_or(now.max_order_value),
            max_futures_value: self.max_futures_value.unwrap_or(now.max_futures_value),
        }
    }
}

fn not_saved(message: impl ToString) -> Answer {
    error(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", message)
}

/// The HTTP status and code for a broker that cannot be switched to.
fn refused(e: &ActiveError) -> Answer {
    match e {
        ActiveError::UnknownBroker(_) => error(StatusCode::NOT_FOUND, "unknown_broker", e),
        ActiveError::PaperIsAMode | ActiveError::NoOrders(_) => invalid(e),
        ActiveError::NotLoggedIn { .. } => error(StatusCode::CONFLICT, "not_logged_in", e),
        ActiveError::Orders(_) => needs_confirm(
            None,
            format!("{e}; send confirm to switch without counting them"),
        ),
        // Unlike the others: the switch is made, for this run.
        ActiveError::Save(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "not_saved", e),
    }
}

/// The settings in force. `orders_to` leaves a running replay aside: it
/// says where orders go once the replay stops.
fn current(st: &AppState, active: &ActiveBroker) -> Answer {
    let saved = active.settings();
    let data = json!({
        "risk": st.oms.limits(),
        "broker": {
            "active": saved.active,
            "paper_mode": saved.paper_mode,
            "orders_to": st.oms.usual_broker().id(),
        },
    });
    let body = json!({ "status": "success", "data": data });
    (StatusCode::OK, Json(body))
}

pub async fn read(State(st): State<Shared>, headers: HeaderMap) -> impl IntoResponse {
    if !authorized(&st, &headers, None) {
        return unauthorized();
    }
    let active = st.active.lock().await;
    current(&st, &active)
}

pub async fn change(State(st): State<Shared>, headers: HeaderMap, body: Body) -> impl IntoResponse {
    match read_body(&st, &headers, body) {
        Ok(change) => make(&st, change).await.unwrap_or_else(|refused| refused),
        Err(refused) => refused,
    }
}

/// Checks all of `change`, then makes all of it.
async fn make(st: &AppState, change: SettingsChange) -> Result<Answer, Answer> {
    if change.risk.is_none() && change.broker.is_none() {
        return Err(invalid("give risk or broker settings to change"));
    }
    // Held to the end, so two changes at once do not undo each other.
    let mut active = st.active.lock().await;
    let limits = change.risk.map(|risk| risk.apply_to(st.oms.limits()));
    if let Some(limits) = &limits {
        limits.validate().map_err(invalid)?;
    }
    // Checked once, so nothing below can refuse after a part has changed.
    let next = change.broker.map(|broker| active.check(&broker));
    let next = next.transpose().map_err(|e| refused(&e))?;
    // New orders wait while this is held, so none reaches the old broker
    // after its open orders are counted, or while the limits are saved.
    let mut _hold = None;
    if let Some(next) = &next {
        let hold = _hold.insert(st.oms.hold().await);
        // With `confirm`, not even an order that never gets an answer keeps
        // you at its broker. It stays there.
        if !change.confirm {
            if !hold.is_quiet() {
                return Err(needs_confirm(
                    None,
                    "an order is still waiting for its broker's answer: try again shortly, or send confirm to switch anyway",
                ));
            }
            let open = active.preview(next, &st.oms).await;
            match open.map_err(|e| refused(&e))? {
                0 => {}
                open => return Err(open_orders(open, st.oms.usual_broker().id())),
            }
        }
    }
    if let Some(limits) = limits {
        let (store, saved) = (st.store.clone(), limits.clone());
        match tokio::task::spawn_blocking(move || store.save_settings(&saved)).await {
            Ok(Ok(())) => st.oms.set_limits(limits),
            Ok(Err(e)) => return Err(not_saved(format!("risk limits not changed: {e}"))),
            Err(e) => return Err(not_saved(format!("risk limits not changed: {e}"))),
        }
    }
    if let Some(next) = next {
        active.set(next, &st.oms).map_err(|e| refused(&e))?;
    }
    Ok(current(st, &active))
}

fn open_orders(open: usize, broker: &str) -> Answer {
    let message = format!(
        "{open} open at {broker}: they keep running there, out of Prism's view; send confirm to switch"
    );
    needs_confirm(Some(open), message)
}

/// The refusal of a switch that would leave `open` orders behind; `None` if
/// they could not be counted.
fn needs_confirm(open: Option<usize>, message: impl ToString) -> Answer {
    let (status, Json(mut body)) = error(StatusCode::CONFLICT, "open_orders", message);
    body["open_orders"] = json!(open);
    (status, Json(body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::orders::tests::{keyed, parsed, read as answered};
    use crate::replay::tests::paper;
    use crate::tests::state;
    use async_trait::async_trait;
    use prism_broker::{
        BrokerError, BrokerPlugin, BrokerResult, Capabilities, ExecutionBroker, Registry,
        SessionStatus,
    };
    use prism_core::*;
    use prism_oms::{BrokerSettings, Oms, PaperPlugin};
    use prism_store::Store;
    use rust_decimal_macros::dec;
    use serde_json::Value;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::sync::broadcast;

    /// A second broker, whose orders rest.
    #[derive(Clone)]
    struct Sandbox(Arc<Inner>);

    struct Inner {
        id: &'static str,
        session: Mutex<SessionStatus>,
        /// Places never get an answer.
        hung: Mutex<bool>,
        orders: Mutex<Vec<OrderRequest>>,
        /// How long the order book takes, or `None` if it cannot be read.
        read: Mutex<Option<Duration>>,
        updates: broadcast::Sender<OrderUpdate>,
    }

    impl Sandbox {
        fn new(id: &'static str) -> Self {
            Self(Arc::new(Inner {
                id,
                session: Mutex::new(SessionStatus::LoggedIn),
                hung: Mutex::default(),
                orders: Mutex::default(),
                read: Mutex::new(Some(Duration::ZERO)),
                updates: broadcast::channel(1).0,
            }))
        }

        fn held(&self) -> usize {
            self.0.orders.lock().unwrap().len()
        }
    }

    impl BrokerPlugin for Sandbox {
        fn id(&self) -> &'static str {
            self.0.id
        }
        fn display_name(&self) -> &'static str {
            "Sandbox"
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                orders: true,
                sandbox: true,
                ..Capabilities::default()
            }
        }
        fn session_status(&self) -> SessionStatus {
            *self.0.session.lock().unwrap()
        }
        fn execution(&self) -> Option<Arc<dyn ExecutionBroker>> {
            Some(Arc::new(self.clone()))
        }
    }

    #[async_trait]
    impl ExecutionBroker for Sandbox {
        fn id(&self) -> &'static str {
            self.0.id
        }
        async fn place_order(
            &self,
            _: &OrderTag,
            req: &OrderRequest,
        ) -> BrokerResult<BrokerOrderId> {
            if *self.0.hung.lock().unwrap() {
                std::future::pending::<()>().await;
            }
            self.0.orders.lock().unwrap().push(req.clone());
            Ok(BrokerOrderId(self.held().to_string()))
        }
        async fn modify_order(&self, _: &BrokerOrderId, _: &OrderRequest) -> BrokerResult<()> {
            Ok(())
        }
        async fn cancel_order(&self, _: &BrokerOrderId) -> BrokerResult<()> {
            Ok(())
        }
        async fn orders(&self) -> BrokerResult<Vec<BrokerOrder>> {
            let read = *self.0.read.lock().unwrap();
            tokio::time::sleep(read.ok_or(BrokerError::Network("down".into()))?).await;
            let orders = self.0.orders.lock().unwrap();
            let open = |(i, request): (usize, &OrderRequest)| BrokerOrder {
                broker_order_id: BrokerOrderId((i + 1).to_string()),
                tag: None,
                request: request.clone(),
                status: OrderStatus::Open,
                filled_quantity: 0,
                average_price: None,
                reason: None,
                updated_at: None,
            };
            Ok(orders.iter().enumerate().map(open).collect())
        }
        async fn positions(&self) -> BrokerResult<Vec<Position>> {
            Ok(vec![])
        }
        fn order_updates(&self) -> broadcast::Receiver<OrderUpdate> {
            self.0.updates.subscribe()
        }
    }

    /// An engine with paper and the sandbox, the latter active or not.
    fn engine(active: Option<&str>) -> (Shared, Sandbox) {
        let (st, sandbox, _) = two_brokers(active);
        (st, sandbox)
    }

    fn two_brokers(active: Option<&str>) -> (Shared, Sandbox, Sandbox) {
        let other = Sandbox::new("other");
        let (sandbox, paper, store) = (
            Sandbox::new("sandbox"),
            paper(),
            Store::open_in_memory().unwrap(),
        );
        let registry = Registry::new(vec![
            Arc::new(PaperPlugin::new(paper.clone())),
            Arc::new(sandbox.clone()),
            Arc::new(other.clone()),
        ]);
        let oms = Oms::new(paper, RiskLimits::default());
        let saved = BrokerSettings {
            active: active.map(str::to_owned),
            paper_mode: false,
        };
        let saver = store.clone();
        let active = ActiveBroker::restore(registry, saved, &oms)
            .with_saver(move |s| saver.save_settings(s).map_err(|e| e.to_string()));
        let st = AppState {
            oms,
            choice: active.choices(),
            active: tokio::sync::Mutex::new(active),
            store,
            ..state("key")
        };
        (Arc::new(st), sandbox, other)
    }

    #[tokio::test]
    async fn a_choice_that_cannot_be_saved_has_its_own_code() {
        let paper = paper();
        let registry = Registry::new(vec![
            Arc::new(PaperPlugin::new(paper.clone())),
            Arc::new(Sandbox::new("sandbox")),
        ]);
        let oms = Oms::new(paper, RiskLimits::default());
        let active = ActiveBroker::restore(registry, BrokerSettings::default(), &oms)
            .with_saver(|_| Err("the disk is full".into()));
        let st = Arc::new(AppState {
            oms,
            choice: active.choices(),
            active: tokio::sync::Mutex::new(active),
            ..state("key")
        });
        let (status, body) = put(&st, json!({ "broker": { "active": "sandbox" } })).await;
        // It is made all the same, so the app must not call it refused.
        assert_eq!((status, &body["code"]), (500, &json!("not_saved")));
        assert_eq!(get(&st).await["broker"]["orders_to"], "sandbox");
    }

    async fn get(st: &Shared) -> Value {
        let (status, body) = answered(read(State(st.clone()), keyed("key")).await).await;
        assert_eq!(status, 200, "{body}");
        body["data"].clone()
    }

    async fn put(st: &Shared, body: Value) -> (u16, Value) {
        let body = parsed(body).await;
        answered(change(State(st.clone()), keyed("key"), body).await).await
    }

    fn infy(quantity: u32) -> OrderRequest {
        OrderRequest {
            instrument: InstrumentKey::new(Exchange::Nse, "INFY"),
            side: Side::Buy,
            quantity,
            order_type: OrderType::Limit,
            product: Product::Cnc,
            price: Some(dec!(100)),
            trigger_price: None,
            validity: Validity::Day,
            strategy: None,
        }
    }

    #[tokio::test]
    async fn settings_read_back() {
        let (st, _) = engine(None);
        let expected = json!({
            "risk": {
                "max_quantity": 5000,
                "max_lots": 20,
                "max_order_value": "200000",
                "max_futures_value": "2000000",
            },
            "broker": { "active": null, "paper_mode": false, "orders_to": "paper" },
        });
        assert_eq!(get(&st).await, expected);
        let (status, _) = answered(read(State(st.clone()), keyed("wrong")).await).await;
        assert_eq!(status, 401);
        let body = parsed(json!({ "risk": { "max_lots": 5 } })).await;
        let (status, _) = answered(change(State(st), keyed("wrong"), body).await).await;
        assert_eq!(status, 401);
    }

    #[tokio::test]
    async fn a_limit_changes_alone_and_is_saved() {
        let (st, _) = engine(None);
        let limits = json!({ "risk": { "max_lots": 5, "max_order_value": 150000.5 } });
        let (status, body) = put(&st, limits).await;
        assert_eq!(status, 200, "{body}");
        let expected = RiskLimits {
            max_lots: 5,
            max_order_value: dec!(150000.5),
            ..RiskLimits::default()
        };
        assert_eq!(st.oms.limits(), expected);
        assert_eq!(st.store.load_settings::<RiskLimits>().unwrap(), expected);
        assert_eq!(body["data"], get(&st).await);
        assert_eq!(body["data"]["risk"]["max_lots"], 5);
    }

    #[tokio::test]
    async fn a_value_limit_is_kept_to_the_last_digit() {
        let (st, _) = engine(None);
        let body = r#"{ "risk": { "max_order_value": 9007199254740992.5 } }"#;
        let body = parsed(body).await;
        let (status, body) = answered(change(State(st.clone()), keyed("key"), body).await).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(
            body["data"]["risk"]["max_order_value"],
            "9007199254740992.5"
        );
        let saved = st.store.load_settings::<RiskLimits>().unwrap();
        assert_eq!(saved.max_order_value, dec!(9007199254740992.5));
    }

    #[tokio::test]
    async fn bad_settings_change_nothing() {
        let (st, _) = engine(None);
        let good = json!({ "max_lots": 5 });
        for (body, status, code) in [
            (json!({}), 400, "invalid_request"),
            (json!({ "risk": { "max_lot": 5 } }), 400, "invalid_request"),
            (json!({ "risks": good }), 400, "invalid_request"),
            (json!({ "risk": { "max_lots": 0 } }), 400, "invalid_request"),
            (
                json!({ "risk": { "max_lots": 5, "max_order_value": -1 } }),
                400,
                "invalid_request",
            ),
            (
                json!({ "risk": good, "broker": { "active": "gone" } }),
                404,
                "unknown_broker",
            ),
            (
                json!({ "risk": good, "broker": { "active": "paper" } }),
                400,
                "invalid_request",
            ),
        ] {
            let (s, b) = put(&st, body.clone()).await;
            assert_eq!((s, &b["code"]), (status, &json!(code)), "{body}: {b}");
        }
        assert_eq!(st.oms.limits(), RiskLimits::default());
        let saved = st.store.load_settings::<RiskLimits>().unwrap();
        assert_eq!(saved, RiskLimits::default());
        assert_eq!(st.oms.broker().id(), "paper");
    }

    #[tokio::test]
    async fn a_switch_with_open_orders_needs_confirm() {
        let (st, sandbox) = engine(Some("sandbox"));
        for _ in 0..2 {
            st.oms.submit(&infy(1), None).await.unwrap();
        }
        let to_paper = json!({ "risk": { "max_lots": 5 }, "broker": { "paper_mode": true } });
        let (status, body) = put(&st, to_paper.clone()).await;
        assert_eq!((status, &body["code"]), (409, &json!("open_orders")));
        assert_eq!(body["open_orders"], 2);
        assert_eq!(st.oms.broker().id(), "sandbox");
        assert_eq!(st.oms.limits(), RiskLimits::default());

        let mut confirmed = to_paper;
        confirmed["confirm"] = json!(true);
        let (status, body) = put(&st, confirmed).await;
        assert_eq!(status, 200, "{body}");
        let broker = json!({ "active": "sandbox", "paper_mode": true, "orders_to": "paper" });
        assert_eq!(body["data"]["broker"], broker);
        assert_eq!(st.oms.limits().max_lots, 5);
        assert_eq!(sandbox.held(), 2, "they stay at the old broker");
        let saved = st.store.load_settings::<BrokerSettings>().unwrap();
        assert!(saved.paper_mode);
    }

    #[tokio::test]
    async fn a_broker_that_does_not_answer_can_be_left() {
        let (st, sandbox) = engine(Some("sandbox"));
        *sandbox.0.read.lock().unwrap() = None;
        let (status, body) = put(&st, json!({ "broker": { "paper_mode": true } })).await;
        assert_eq!((status, &body["code"]), (409, &json!("open_orders")));
        assert_eq!(body["open_orders"], Value::Null);
        assert_eq!(st.oms.broker().id(), "sandbox");
        let confirmed = json!({ "broker": { "paper_mode": true }, "confirm": true });
        assert_eq!(put(&st, confirmed).await.0, 200);
        assert_eq!(st.oms.broker().id(), "paper");
    }

    #[tokio::test(start_paused = true)]
    async fn a_broker_with_a_hung_order_can_be_left() {
        let (st, sandbox) = engine(Some("sandbox"));
        *sandbox.0.hung.lock().unwrap() = true;
        let hung = st.clone();
        let order = tokio::spawn(async move { hung.oms.submit(&infy(1), None).await });
        tokio::time::sleep(Duration::from_secs(60)).await;

        let (status, body) = put(&st, json!({ "broker": { "paper_mode": true } })).await;
        assert_eq!((status, &body["code"]), (409, &json!("open_orders")));
        assert_eq!(body["open_orders"], Value::Null);
        assert_eq!(st.oms.broker().id(), "sandbox");
        let confirmed = json!({ "broker": { "paper_mode": true }, "confirm": true });
        let (status, body) = put(&st, confirmed).await;
        assert_eq!(status, 200, "{body}");
        st.oms.submit(&infy(2), None).await.unwrap();
        assert_eq!(st.oms.orders().await.unwrap().broker, "paper");
        assert!(!order.is_finished());
        order.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn no_order_slips_to_a_broker_that_is_being_left() {
        let (st, sandbox) = engine(Some("sandbox"));
        *sandbox.0.hung.lock().unwrap() = true;
        let hung = st.clone();
        let order = tokio::spawn(async move { hung.oms.submit(&infy(1), None).await });
        tokio::time::sleep(Duration::from_millis(1)).await;
        *sandbox.0.hung.lock().unwrap() = false;

        // It waits behind the hung one, and still does while the limits are
        // saved.
        let late = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            st.oms.submit(&infy(2), None).await.unwrap()
        };
        let both = json!({
            "risk": { "max_lots": 5 }, "broker": { "paper_mode": true }, "confirm": true
        });
        let ((status, body), _) = tokio::join!(put(&st, both), late);
        assert_eq!(status, 200, "{body}");
        assert_eq!(sandbox.held(), 0);
        assert_eq!(st.oms.orders().await.unwrap().rows.len(), 1);
        order.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_that_ends_midway_leaves_no_half_change() {
        let (st, sandbox, other) = two_brokers(Some("sandbox"));
        *sandbox.0.read.lock().unwrap() = Some(Duration::from_secs(1));
        let both = json!({ "risk": { "max_lots": 5 }, "broker": { "active": "other" } });
        // While the sandbox's open orders are being counted.
        let ends = async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            *other.0.session.lock().unwrap() = SessionStatus::Expired;
        };
        let ((status, body), ()) = tokio::join!(put(&st, both), ends);
        // As if it had ended just after the switch: paper until you log in.
        assert_eq!(status, 200, "{body}");
        assert_eq!(st.oms.limits().max_lots, 5);
        let broker = json!({ "active": "other", "paper_mode": false, "orders_to": "paper" });
        assert_eq!(body["data"]["broker"], broker);
    }

    #[tokio::test(start_paused = true)]
    async fn orders_wait_for_a_switch() {
        let (st, sandbox) = engine(Some("sandbox"));
        *sandbox.0.read.lock().unwrap() = Some(Duration::from_secs(1));
        // Sent while the sandbox's open orders are being counted.
        let order = async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            st.oms.submit(&infy(1), None).await.unwrap()
        };
        let switch = put(&st, json!({ "broker": { "paper_mode": true } }));
        let ((status, body), _) = tokio::join!(switch, order);
        assert_eq!(status, 200, "{body}");
        assert_eq!(sandbox.held(), 0);
        assert_eq!(st.oms.orders().await.unwrap().rows.len(), 1);
    }

    #[tokio::test]
    async fn a_late_resume_leaves_a_newer_halt() {
        let (st, _) = engine(None);
        let post = async |body: serde_json::Value| {
            let body = serde_json::from_value(body).unwrap();
            let answer = crate::kill_switch(State(st.clone()), keyed("key"), Ok(Json(body)));
            answered(answer.await).await
        };
        let seen = post(json!({ "halt": true })).await.1["halts"].clone();
        // Two that were sent one after the other, and came the wrong way round.
        post(json!({ "halt": true })).await;
        let (status, body) = post(json!({ "halt": false, "halts": seen })).await;
        assert_eq!((status, &body["code"]), (409, &json!("halted_again")));
        assert!(st.oms.is_halted());
        let (status, body) = post(json!({ "halt": false, "halts": 2 })).await;
        assert_eq!((status, &body["halted"]), (200, &json!(false)));
        // Without the number it is as before.
        post(json!({ "halt": true })).await;
        assert_eq!(post(json!({ "halt": false })).await.0, 200);
        assert!(!st.oms.is_halted());
    }

    #[tokio::test]
    async fn the_kill_switch_can_be_read() {
        let (st, _) = engine(None);
        for halted in [false, true] {
            if halted {
                st.oms.halt();
            }
            let answer = crate::kill_switch_state(State(st.clone()), keyed("key")).await;
            let expected =
                json!({ "status": "success", "halted": halted, "halts": u64::from(halted) });
            assert_eq!(answered(answer).await, (200, expected));
        }
        let answer = crate::kill_switch_state(State(st.clone()), keyed("wrong")).await;
        assert_eq!(answered(answer).await.0, 401);
    }
}
