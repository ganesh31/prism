//! The guided Nuvama login (docs/SPEC.md, Broker login and secrets).
//!
//! 1. `prism-engine login nuvama` asks the running engine to start a login
//!    (`POST /api/v1/login/nuvama`). The engine records a one-time pending
//!    login, in memory only, valid for 10 minutes, and answers with
//!    Nuvama's login page, which the command opens in your browser.
//! 2. After you log in, Nuvama redirects to `GET /nuvama/callback` with
//!    `request_id`. The callback is accepted only as a page load, while the
//!    pending login exists; the first login that succeeds uses it up, and
//!    one that fails leaves it in place (docs/adr/0005, amended in M2).
//! 3. The engine runs Nuvama's two session calls, stores the session in
//!    `nuvama.session_token` and starts using it. If the account differs
//!    from the last session's, the page and the log say so.

use crate::{Shared, error, unauthorized};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse},
};
use chrono::Utc;
use prism_broker::BrokerPlugin;
use prism_broker_nuvama::{NUVAMA_ID, RequestId};
use prism_secrets::{SecretName, SecretStore, SecretString, names};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path as FsPath;

/// `POST /api/v1/login/{broker}`: records a pending login and answers with
/// the page to open. Only Nuvama has a browser login in the MVP; the Dhan
/// sandbox token is pasted once (`secrets set`).
pub async fn start(
    State(st): State<Shared>,
    headers: HeaderMap,
    Path(broker): Path<String>,
) -> impl IntoResponse {
    if !crate::authorized(&st, &headers, None) {
        return unauthorized();
    }
    if broker != NUVAMA_ID {
        return error(
            StatusCode::NOT_FOUND,
            "unknown_broker",
            format!("{broker:?} has no browser login; only nuvama does"),
        );
    }
    let Some(login_url) = st.nuvama.login_page_url() else {
        return error(
            StatusCode::CONFLICT,
            "broker_not_set_up",
            "Nuvama is not set up: store nuvama.api_key and nuvama.api_secret with `prism-engine secrets set`",
        );
    };
    let expires_at = st.pending.start(NUVAMA_ID, Utc::now());
    tracing::info!(%expires_at, "Nuvama login started; waiting for the callback");
    (
        StatusCode::OK,
        Json(json!({
            "status": "success",
            "broker": NUVAMA_ID,
            "login_url": login_url,
            "expires_at": expires_at,
        })),
    )
}

/// `GET /nuvama/callback`: Nuvama's redirect after you log in. It carries
/// no API key (it comes from the browser); the pending login is what
/// admits it.
pub async fn nuvama_callback(
    State(st): State<Shared>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let (status, message) = if is_page_load(&headers) {
        finish(&st, &query).await
    } else {
        tracing::warn!("refused a Nuvama callback that was not a page load");
        (
            StatusCode::FORBIDDEN,
            "The login callback opens only as a page in your browser.".into(),
        )
    };
    let title = if status.is_success() {
        "Logged in to Nuvama"
    } else {
        "Nuvama login not completed"
    };
    (
        status,
        Html(format!(
            "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>{title}</title></head>\
             <body style=\"font-family:system-ui,sans-serif;margin:3rem\"><h1>{title}</h1><p>{message}</p></body></html>"
        )),
    )
}

/// Nuvama's redirect is a top-level navigation. A browser marks an image,
/// script, frame or `fetch` request from another page with another
/// `Sec-Fetch-Dest`, so those are refused. A client that sends no such
/// header (an older browser, curl) is let through.
fn is_page_load(headers: &HeaderMap) -> bool {
    headers
        .get("sec-fetch-dest")
        .is_none_or(|v| v.as_bytes().eq_ignore_ascii_case(b"document"))
}

/// The callback's work; the answer is the status and the sentence to show.
async fn finish(st: &crate::AppState, query: &HashMap<String, String>) -> (StatusCode, String) {
    // Checked, not used up: a callback that fails below leaves the pending
    // login in place, so a junk request cannot spoil your login.
    let attempt = match st.pending.check(NUVAMA_ID, Utc::now()) {
        Ok(attempt) => attempt,
        Err(refused) => {
            tracing::warn!(%refused, "refused a Nuvama callback");
            return (StatusCode::FORBIDDEN, refused.to_string());
        }
    };
    let request_id = match RequestId::from_query(query) {
        Ok(id) => id,
        Err(e) => {
            tracing::warn!(error = e.detail(), "Nuvama callback without a request id");
            return (StatusCode::BAD_REQUEST, e.to_string());
        }
    };
    let record = st.record_dir.as_deref().map(|dir| {
        move |name: &str, answer: &prism_broker_nuvama::Answer| record(dir, name, answer)
    });
    let recorder = record
        .as_ref()
        .map(|r| r as &(dyn Fn(&str, &prism_broker_nuvama::Answer) + Send + Sync));
    let session = match st.nuvama.complete_login(&request_id, recorder).await {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(error = e.detail(), "Nuvama login failed");
            return (StatusCode::BAD_GATEWAY, e.to_string());
        }
    };
    let account_type = session.account_type.clone();
    // Stored and installed in one step, and only for the login this
    // callback was checked against. A failure to store leaves the pending
    // login in place.
    let published = st.pending.commit(NUVAMA_ID, attempt, Utc::now(), || {
        store_session(st.secrets.as_ref(), &session.to_json())?;
        let changed = account_changed(st.nuvama.account_id().as_deref(), &session.account_id);
        st.nuvama.install(session);
        Ok::<_, prism_secrets::SecretError>(changed)
    });
    let changed = match published {
        Ok(Ok(changed)) => changed,
        Ok(Err(e)) => {
            tracing::error!(%e, "could not store the Nuvama session");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!(
                    "Logged in, but the session could not be stored in the keychain: {e}. Unlock the keychain, then log in again."
                ),
            );
        }
        Err(refused) => {
            tracing::warn!(%refused, "refused a Nuvama callback after its login");
            return (StatusCode::FORBIDDEN, refused.to_string());
        }
    };
    tracing::info!(
        account_type,
        status = ?st.nuvama.session_status(),
        "Nuvama logged in"
    );
    if changed {
        tracing::warn!("this Nuvama session is for a different account than the last one");
        return (StatusCode::OK, ACCOUNT_CHANGED.into());
    }
    (
        StatusCode::OK,
        "The session is stored. You can close this tab.".into(),
    )
}

const ACCOUNT_CHANGED: &str = "The session is stored, but it is for a different Nuvama account \
     than the last one. If you did not just log in to another account, run \
     `prism-engine login nuvama` again.";

/// A new session for another account than the stored one. That is expected
/// if you switched accounts; otherwise another page may have sent its own
/// request id.
fn account_changed(previous: Option<&str>, new: &str) -> bool {
    previous.is_some_and(|p| p != new)
}

fn store_session(store: &dyn SecretStore, json: &str) -> prism_secrets::SecretResult<()> {
    store.set(
        SecretName::parse(names::NUVAMA_SESSION_TOKEN)?,
        &SecretString::from(json.to_owned()),
    )
}

/// Writes an already redacted answer to `dir/<name>.json`, for `testdata/nuvama/`.
fn record(dir: &FsPath, name: &str, answer: &prism_broker_nuvama::Answer) {
    let path = dir.join(format!("{name}.json"));
    let text = serde_json::to_string_pretty(answer).expect("an answer always serializes");
    match std::fs::write(&path, text + "\n") {
        Ok(()) => tracing::info!(path = %path.display(), "recorded a redacted Nuvama answer"),
        Err(e) => tracing::warn!(path = %path.display(), %e, "could not record a Nuvama answer"),
    }
}

/// The brokers `prism-engine login` knows.
#[derive(clap::ValueEnum, Clone, Copy, Debug)]
pub enum LoginBroker {
    Nuvama,
}

/// `prism-engine login nuvama`: asks the running engine to start the login
/// and opens the page it answers with.
pub async fn run(
    store: &dyn SecretStore,
    port: u16,
    _broker: LoginBroker,
    out: &mut dyn std::io::Write,
) -> anyhow::Result<()> {
    let key = store
        .get(SecretName::parse(names::ENGINE_API_KEY)?)?
        .ok_or_else(|| anyhow::anyhow!("no engine API key yet: start prism-engine once first"))?;
    let resp = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/api/v1/login/{NUVAMA_ID}"))
        .header("x-api-key", prism_secrets::ExposeSecret::expose_secret(&key))
        .send()
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "prism-engine is not running on 127.0.0.1:{port}. Start it with `prism-engine`, then run this again."
            )
        })?;
    let status = resp.status().as_u16();
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    let url = login_url(status, &body)?;
    writeln!(
        out,
        "Opening Nuvama's login page. Log in within 10 minutes; the engine stores the session when Nuvama sends you back."
    )?;
    if open::that_detached(&url).is_err() {
        writeln!(out, "Could not open a browser. Open this address: {url}")?;
    }
    Ok(())
}

/// The login page from the engine's answer, or the engine's message.
fn login_url(status: u16, body: &Value) -> anyhow::Result<String> {
    match body.get("login_url").and_then(Value::as_str) {
        Some(url) if status == 200 => Ok(url.to_owned()),
        _ => {
            let msg = body
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("no message");
            anyhow::bail!("the engine did not start the login ({status}): {msg}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[tokio::test]
    async fn a_callback_without_a_pending_login_is_refused() {
        let st = crate::tests::state("k");
        let (status, msg) = finish(&st, &query(&[("request_id", "r1")])).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(msg.contains("start the login again"), "{msg}");
    }

    #[tokio::test]
    async fn a_stale_pending_login_is_refused() {
        let st = crate::tests::state("k");
        st.pending
            .start(NUVAMA_ID, Utc::now() - chrono::Duration::minutes(11));
        let (status, msg) = finish(&st, &query(&[("request_id", "r1")])).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(msg.contains("more than 10 minutes"), "{msg}");
    }

    #[tokio::test]
    async fn a_failed_callback_leaves_the_pending_login() {
        let st = crate::tests::state("k");
        st.pending.start(NUVAMA_ID, Utc::now());
        // No request id: refused, but the pending login is still there.
        let (status, _) = finish(&st, &query(&[])).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = finish(&st, &query(&[])).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(st.pending.check(NUVAMA_ID, Utc::now()).is_ok());
    }

    #[test]
    fn only_a_page_load_reaches_the_callback() {
        let with = |dest: &str| {
            let mut h = HeaderMap::new();
            h.insert("sec-fetch-dest", dest.parse().unwrap());
            is_page_load(&h)
        };
        assert!(with("document"));
        assert!(with("Document"));
        assert!(!with("image"));
        assert!(!with("script"));
        assert!(!with("iframe"));
        assert!(!with("empty"));
        assert!(is_page_load(&HeaderMap::new()));
    }

    #[test]
    fn a_different_account_is_flagged() {
        assert!(!account_changed(None, "ACC1"));
        assert!(!account_changed(Some("ACC1"), "ACC1"));
        assert!(account_changed(Some("ACC1"), "ACC2"));
    }

    #[test]
    fn the_engine_answer_gives_the_login_page() {
        let ok = json!({"status": "success", "login_url": "https://example.test/login"});
        assert_eq!(login_url(200, &ok).unwrap(), "https://example.test/login");
        let not_set_up = json!({"status": "error", "code": "broker_not_set_up", "message": "Nuvama is not set up"});
        let e = login_url(409, &not_set_up).unwrap_err().to_string();
        assert!(e.contains("409") && e.contains("not set up"), "{e}");
    }

    #[test]
    fn a_session_goes_to_the_keychain_entry() {
        let store = prism_secrets::MemoryStore::default();
        store_session(&store, "{\"auth\":\"x\"}").unwrap();
        let name = SecretName::parse(names::NUVAMA_SESSION_TOKEN).unwrap();
        assert_eq!(
            prism_secrets::ExposeSecret::expose_secret(&store.get(name).unwrap().unwrap()),
            "{\"auth\":\"x\"}"
        );
    }
}
