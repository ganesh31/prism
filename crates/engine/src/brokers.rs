//! `GET /api/v1/brokers`: every broker and whether you are logged in
//! (docs/SPEC.md, Engine API). No broker is asked.

use crate::login::in_browser;
use crate::orders::Answer;
use crate::{Shared, authorized, unauthorized};
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use prism_broker::{BrokerPlugin, Capabilities, SessionStatus};
use serde_json::json;

/// A login state in the words of this API and of `/ws`.
pub fn session(status: SessionStatus) -> &'static str {
    match status {
        SessionStatus::LoggedIn => "logged_in",
        SessionStatus::Expired => "expired",
        SessionStatus::NotSetUp => "not_set_up",
    }
}

pub async fn list(State(st): State<Shared>, headers: HeaderMap) -> Answer {
    if !authorized(&st, &headers, None) {
        return unauthorized();
    }
    let rows: Vec<_> = st.brokers.all().iter().map(|p| row(p.as_ref())).collect();
    let body = json!({ "status": "success", "data": rows });
    (StatusCode::OK, Json(body))
}

fn row(plugin: &dyn BrokerPlugin) -> serde_json::Value {
    // Named one by one, so a new capability can't be forgotten here.
    let Capabilities {
        live_data,
        history,
        orders,
        sandbox,
        order_updates,
    } = plugin.capabilities();
    json!({
        "broker": plugin.id(),
        "name": plugin.display_name(),
        "session": session(plugin.session_status()),
        "browser_login": in_browser(plugin.id()),
        "capabilities": {
            "live_data": live_data,
            "history": history,
            "orders": orders,
            "sandbox": sandbox,
            "order_updates": order_updates,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AppState;
    use crate::orders::tests::{keyed, read};
    use crate::tests::state;
    use axum::extract::Path;
    use prism_broker::Registry;
    use prism_broker_nuvama::NuvamaPlugin;
    use prism_oms::PaperPlugin;
    use std::sync::Arc;

    fn engine() -> Shared {
        Arc::new(AppState {
            brokers: Registry::new(vec![
                Arc::new(PaperPlugin::new(crate::replay::tests::paper())),
                Arc::new(NuvamaPlugin::new(None, None)),
            ]),
            ..state("key")
        })
    }

    #[tokio::test]
    async fn every_broker_is_listed_with_its_login() {
        let (status, body) = read(list(State(engine()), keyed("key")).await).await;
        // Exactly these fields, so no secret or account id can slip in.
        let expected = json!({
            "status": "success",
            "data": [
                {
                    "broker": "paper",
                    "name": "Paper",
                    "session": "logged_in",
                    "browser_login": false,
                    "capabilities": {
                        "live_data": false,
                        "history": false,
                        "orders": true,
                        "sandbox": true,
                        "order_updates": true,
                    },
                },
                {
                    "broker": "nuvama",
                    "name": "Nuvama",
                    "session": "not_set_up",
                    "browser_login": true,
                    "capabilities": {
                        "live_data": false,
                        "history": false,
                        "orders": false,
                        "sandbox": false,
                        "order_updates": false,
                    },
                },
            ],
        });
        assert_eq!((status, body), (200, expected));
    }

    #[tokio::test]
    async fn the_list_needs_the_key() {
        let (status, body) = read(list(State(engine()), keyed("wrong")).await).await;
        assert_eq!((status, &body["code"]), (401, &json!("invalid_api_key")));
        assert!(body.get("data").is_none());
    }

    #[tokio::test]
    async fn browser_login_is_what_the_login_endpoint_accepts() {
        let st = engine();
        let (_, body) = read(list(State(st.clone()), keyed("key")).await).await;
        let rows = body["data"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        for row in rows {
            let broker = Path(row["broker"].as_str().unwrap().to_owned());
            let answer = crate::login::start(State(st.clone()), keyed("key"), broker).await;
            let (_, started) = read(answer).await;
            let accepted = started["code"] != "unknown_broker";
            assert_eq!(row["browser_login"], accepted, "{row}");
        }
    }
}
