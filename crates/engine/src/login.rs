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
//! 3. The engine runs Nuvama's two session calls. A session for the account
//!    last used is stored in `nuvama.session_token` and used at once.
//! 4. Any other session is held in memory until you confirm its account,
//!    since another website or an older tab could have sent the callback.
//!    The app or the command asks you, over endpoints that need the
//!    engine's API key.

use crate::{Shared, error, unauthorized};
use axum::{
    Json,
    extract::{
        Path, Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse},
};
use chrono::Utc;
use prism_broker::{BrokerPlugin, ConfirmRefused, LoginAttempt, LoginProgress};
use prism_broker_nuvama::{NUVAMA_ID, NuvamaSession, RequestId};
use prism_secrets::{SecretName, SecretStore, SecretString, names};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::Path as FsPath;
use std::time::Duration;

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
    if !in_browser(&broker) {
        return unknown_broker(&broker);
    }
    let Some(login_url) = st.nuvama.login_page_url() else {
        return error(
            StatusCode::CONFLICT,
            "broker_not_set_up",
            "Nuvama is not set up: store nuvama.api_key and nuvama.api_secret with `prism-engine secrets set`",
        );
    };
    let (LoginAttempt(login_id), expires_at) = st.pending.start(NUVAMA_ID, Utc::now);
    tracing::info!(%expires_at, "Nuvama login started; waiting for the callback");
    (
        StatusCode::OK,
        Json(json!({
            "status": "success",
            "broker": NUVAMA_ID,
            "login_id": login_id,
            "login_url": login_url,
            "expires_at": expires_at,
        })),
    )
}

/// Whether you log in to `broker` in the browser, through these endpoints.
pub fn in_browser(broker: &str) -> bool {
    broker == NUVAMA_ID
}

fn unknown_broker(broker: &str) -> (StatusCode, Json<Value>) {
    error(
        StatusCode::NOT_FOUND,
        "unknown_broker",
        format!("{broker:?} has no browser login; only nuvama does"),
    )
}

/// Which login a request is about: the `login_id` its start answered with.
#[derive(Deserialize)]
pub struct LoginRef {
    login_id: u64,
}

/// `GET /api/v1/login/{broker}?login_id=…`: how far that login has come.
/// `login` is `waiting`, `confirm` (with the accounts to show) or `done`.
pub async fn progress(
    State(st): State<Shared>,
    headers: HeaderMap,
    Path(broker): Path<String>,
    query: Result<Query<LoginRef>, QueryRejection>,
) -> impl IntoResponse {
    if !crate::authorized(&st, &headers, None) {
        return unauthorized();
    }
    if !in_browser(&broker) {
        return unknown_broker(&broker);
    }
    let attempt = match query {
        Ok(Query(q)) => LoginAttempt(q.login_id),
        Err(e) => return error(StatusCode::BAD_REQUEST, "invalid_request", e.body_text()),
    };
    let account = |s: &NuvamaSession| s.account_id.clone();
    let body = match st.pending.progress(NUVAMA_ID, attempt, Utc::now, account) {
        Ok(LoginProgress::Waiting) => json!({ "status": "success", "login": "waiting" }),
        Ok(LoginProgress::Done) => json!({ "status": "success", "login": "done" }),
        Ok(LoginProgress::Confirm(account_id)) => json!({
            "status": "success",
            "login": "confirm",
            "account_id": account_id,
            "stored_account_id": st.nuvama.account_id(),
        }),
        Err(ended) => return error(StatusCode::CONFLICT, "login_ended", ended),
    };
    (StatusCode::OK, Json(body))
}

/// Your answer to "use this account?".
#[derive(Deserialize)]
pub struct Confirmation {
    login_id: u64,
    /// The account you were shown.
    account_id: String,
    /// `false` ends the login and drops its session.
    accept: bool,
}

/// `POST /api/v1/login/{broker}/confirm`: stores the held session and starts
/// using it, or drops it.
pub async fn confirm(
    State(st): State<Shared>,
    headers: HeaderMap,
    Path(broker): Path<String>,
    body: Result<Json<Confirmation>, JsonRejection>,
) -> impl IntoResponse {
    if !crate::authorized(&st, &headers, None) {
        return unauthorized();
    }
    if !in_browser(&broker) {
        return unknown_broker(&broker);
    }
    match body {
        Ok(Json(answer)) => answer_confirmation(&st, &answer),
        Err(e) => error(StatusCode::BAD_REQUEST, "invalid_request", e.body_text()),
    }
}

fn answer_confirmation(st: &crate::AppState, answer: &Confirmation) -> (StatusCode, Json<Value>) {
    let attempt = LoginAttempt(answer.login_id);
    if !answer.accept {
        return match st.pending.cancel(NUVAMA_ID, attempt, Utc::now) {
            Ok(()) => {
                tracing::info!("Nuvama login declined; its session was dropped");
                (
                    StatusCode::OK,
                    Json(json!({ "status": "success", "login": "declined" })),
                )
            }
            Err(ended) => error(StatusCode::CONFLICT, "login_ended", ended),
        };
    }
    let shown = |s: &NuvamaSession| s.account_id == answer.account_id;
    let published = st
        .pending
        .confirm(NUVAMA_ID, attempt, Utc::now, shown, |s| publish(st, s));
    match published {
        Ok(Ok(())) => {
            tracing::info!(status = ?st.nuvama.session_status(), "Nuvama login confirmed");
            (
                StatusCode::OK,
                Json(json!({ "status": "success", "login": "done" })),
            )
        }
        Ok(Err(e)) => {
            tracing::error!(%e, "could not store the Nuvama session");
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "keychain",
                format!("the session could not be stored in the keychain: {e}"),
            )
        }
        Err(e @ ConfirmRefused::Changed) => error(StatusCode::CONFLICT, "login_changed", e),
        Err(e @ ConfirmRefused::Ended(_)) => error(StatusCode::CONFLICT, "login_ended", e),
    }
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
    page(status, &message)
}

/// What the browser shows after the redirect.
fn page(status: StatusCode, message: &str) -> (StatusCode, Html<String>) {
    let title = match status {
        StatusCode::ACCEPTED => "Confirm this login in Prism",
        s if s.is_success() => "Logged in to Nuvama",
        _ => "Nuvama login not completed",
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
    let attempt = match st.pending.check(NUVAMA_ID, Utc::now) {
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
    settle(st, attempt, session)
}

/// Stores and starts using a session for the account last used. Any other
/// is held until you confirm its account. Both only for the login the
/// callback was checked against.
fn settle(
    st: &crate::AppState,
    attempt: LoginAttempt,
    session: NuvamaSession,
) -> (StatusCode, String) {
    let account_type = session.account_type.clone();
    if st.nuvama.account_id().as_deref() != Some(session.account_id.as_str()) {
        return match st.pending.hold(NUVAMA_ID, attempt, Utc::now, session) {
            Ok(()) => {
                tracing::info!(
                    account_type,
                    "Nuvama login is for a new account; waiting for you to confirm it"
                );
                (StatusCode::ACCEPTED, CONFIRM.into())
            }
            Err(refused) => {
                tracing::warn!(%refused, "refused a Nuvama callback after its login");
                (StatusCode::FORBIDDEN, refused.to_string())
            }
        };
    }
    // A failure to store leaves the pending login in place.
    let published = st
        .pending
        .commit(NUVAMA_ID, attempt, Utc::now, || publish(st, &session));
    match published {
        Ok(Ok(())) => {
            tracing::info!(
                account_type,
                status = ?st.nuvama.session_status(),
                "Nuvama logged in"
            );
            (
                StatusCode::OK,
                "The session is stored. You can close this tab.".into(),
            )
        }
        Ok(Err(e)) => {
            tracing::error!(%e, "could not store the Nuvama session");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!(
                    "Logged in, but the session could not be stored in the keychain: {e}. Unlock the keychain, then log in again."
                ),
            )
        }
        Err(refused) => {
            tracing::warn!(%refused, "refused a Nuvama callback after its login");
            (StatusCode::FORBIDDEN, refused.to_string())
        }
    }
}

/// The account itself is shown only where you confirm it.
const CONFIRM: &str = "This is not the Nuvama account Prism used last. Go back to Prism, or to the \
     terminal where you started this login, and confirm the account there. Nothing is stored until \
     you do.";

/// Stores the session, then starts using it.
fn publish(st: &crate::AppState, session: &NuvamaSession) -> prism_secrets::SecretResult<()> {
    store_session(st.secrets.as_ref(), &session.to_json())?;
    st.nuvama.install(session.clone());
    Ok(())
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

/// `prism-engine login nuvama`: asks the running engine to start the login,
/// opens the page it answers with, then follows the login to its end.
pub async fn run(
    store: &dyn SecretStore,
    port: u16,
    _broker: LoginBroker,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    let key = store
        .get(SecretName::parse(names::ENGINE_API_KEY)?)?
        .ok_or_else(|| anyhow::anyhow!("no engine API key yet: start prism-engine once first"))?;
    let engine = EngineLogin {
        http: reqwest::Client::new(),
        url: format!("http://127.0.0.1:{port}/api/v1/login/{NUVAMA_ID}"),
        key,
    };
    let (status, body) = engine.send(engine.http.post(&engine.url)).await?;
    let url = login_url(status, &body)?;
    let login_id = body["login_id"]
        .as_u64()
        .ok_or_else(|| anyhow::anyhow!("the engine did not say which login it started"))?;
    writeln!(
        out,
        "Opening Nuvama's login page. Log in within 10 minutes and keep this command running."
    )?;
    if open::that_detached(&url).is_err() {
        writeln!(out, "Could not open a browser. Open this address: {url}")?;
    }
    follow(&engine, login_id, input, out).await
}

/// The running engine's login endpoints.
struct EngineLogin {
    http: reqwest::Client,
    url: String,
    key: SecretString,
}

impl EngineLogin {
    async fn send(&self, req: reqwest::RequestBuilder) -> anyhow::Result<(u16, Value)> {
        let resp = req
            .header(
                "x-api-key",
                prism_secrets::ExposeSecret::expose_secret(&self.key),
            )
            .send()
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "prism-engine does not answer at {}. Start it with `prism-engine`, then run this again.",
                    self.url
                )
            })?;
        let status = resp.status().as_u16();
        Ok((status, resp.json().await.unwrap_or(Value::Null)))
    }
}

/// How often the command asks the engine how the login is going.
const POLL: Duration = Duration::from_secs(1);

/// Waits for the login to end, asking you to confirm its account if the
/// engine holds one.
async fn follow(
    engine: &EngineLogin,
    login_id: u64,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    loop {
        let query = engine
            .http
            .get(&engine.url)
            .query(&[("login_id", login_id)]);
        let (status, body) = engine.send(query).await?;
        if status != 200 {
            anyhow::bail!("not logged in: {}", message(&body));
        }
        match body["login"].as_str() {
            Some("waiting") => {
                tokio::time::sleep(POLL).await;
                continue;
            }
            Some("done") => {
                writeln!(out, "Logged in to Nuvama. The session is stored.")?;
                return Ok(());
            }
            Some("confirm") => {}
            _ => anyhow::bail!("the engine gave an answer this command does not know"),
        }
        let account = body["account_id"].as_str().unwrap_or_default();
        let accept = ask(account, body["stored_account_id"].as_str(), input, out)?;
        let answer = engine
            .http
            .post(format!("{}/confirm", engine.url))
            .json(&json!({ "login_id": login_id, "account_id": account, "accept": accept }));
        let (status, body) = engine.send(answer).await?;
        match (status, body["code"].as_str()) {
            (200, _) if accept => {}
            (200, _) => {
                writeln!(out, "Not stored. Nothing has changed.")?;
                return Ok(());
            }
            (_, Some("login_changed")) => {
                writeln!(out, "Another login arrived while you were being asked.")?;
            }
            _ => anyhow::bail!("not logged in: {}", message(&body)),
        }
    }
}

/// Asks whether to use `account`. Only `y` or `yes` is a yes; an empty
/// answer or a closed input is a no.
fn ask(
    account: &str,
    stored: Option<&str>,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
) -> std::io::Result<bool> {
    writeln!(out, "\nNuvama logged in account {account}.")?;
    match stored {
        Some(s) => writeln!(out, "The account used last is {s}.")?,
        None => writeln!(out, "Prism has no Nuvama account stored yet.")?,
    }
    write!(out, "Use this account? [y/N] ")?;
    out.flush()?;
    let mut line = String::new();
    input.read_line(&mut line)?;
    Ok(matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

/// The engine's message in an error answer.
fn message(body: &Value) -> &str {
    body.get("message")
        .and_then(Value::as_str)
        .unwrap_or("no message")
}

/// The login page from the engine's answer, or the engine's message.
fn login_url(status: u16, body: &Value) -> anyhow::Result<String> {
    match body.get("login_url").and_then(Value::as_str) {
        Some(url) if status == 200 => Ok(url.to_owned()),
        _ => anyhow::bail!(
            "the engine did not start the login ({status}): {}",
            message(body)
        ),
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
            .start(NUVAMA_ID, || Utc::now() - chrono::Duration::minutes(11));
        let (status, msg) = finish(&st, &query(&[("request_id", "r1")])).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(msg.contains("more than 10 minutes"), "{msg}");
    }

    #[tokio::test]
    async fn a_failed_callback_leaves_the_pending_login() {
        let st = crate::tests::state("k");
        st.pending.start(NUVAMA_ID, Utc::now);
        // No request id: refused, but the pending login is still there.
        let (status, _) = finish(&st, &query(&[])).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = finish(&st, &query(&[])).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(st.pending.check(NUVAMA_ID, Utc::now).is_ok());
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

    fn session(account: &str) -> NuvamaSession {
        NuvamaSession {
            auth: format!("auth-{account}"),
            source_token: "source".into(),
            app_id_key: "app".into(),
            account_id: account.into(),
            account_type: "EQ".into(),
            logged_in_at: Utc::now(),
        }
    }

    /// The account in the keychain entry, and the one in use.
    fn accounts(st: &crate::AppState) -> (Option<String>, Option<String>) {
        let name = SecretName::parse(names::NUVAMA_SESSION_TOKEN).unwrap();
        let stored =
            st.secrets.get(name).unwrap().and_then(|s| {
                NuvamaSession::from_json(prism_secrets::ExposeSecret::expose_secret(&s))
            });
        (stored.map(|s| s.account_id), st.nuvama.account_id())
    }

    fn both(account: &str) -> (Option<String>, Option<String>) {
        (Some(account.into()), Some(account.into()))
    }

    fn answer(
        st: &crate::AppState,
        LoginAttempt(login_id): LoginAttempt,
        account: &str,
        accept: bool,
    ) -> (StatusCode, Value) {
        let (status, Json(body)) = answer_confirmation(
            st,
            &Confirmation {
                login_id,
                account_id: account.into(),
                accept,
            },
        );
        (status, body)
    }

    #[test]
    fn a_first_login_is_stored_only_once_confirmed() {
        let st = crate::tests::state("k");
        let (a, _) = st.pending.start(NUVAMA_ID, Utc::now);
        let (status, page) = settle(&st, a, session("ACC1"));
        assert_eq!(status, StatusCode::ACCEPTED);
        assert!(!page.contains("ACC1"), "{page}");
        assert_eq!(accounts(&st), (None, None));
        assert_eq!(answer(&st, a, "ACC1", true).0, StatusCode::OK);
        assert_eq!(accounts(&st), both("ACC1"));
    }

    #[test]
    fn the_callback_page_sends_you_back_to_the_app() {
        let st = crate::tests::state("k");
        let (a, _) = st.pending.start(NUVAMA_ID, Utc::now);
        let (status, message) = settle(&st, a, session("ACC1"));
        let (_, Html(shown)) = page(status, &message);
        assert!(
            shown.contains("<h1>Confirm this login in Prism</h1>"),
            "{shown}"
        );
        assert!(
            shown.contains("Go back to Prism, or to the terminal where you started this login, and confirm the account there."),
            "{shown}"
        );
        assert!(!shown.contains("ACC1"));
    }

    #[test]
    fn the_same_account_is_stored_without_asking() {
        let st = crate::tests::state("k");
        publish(&st, &session("ACC1")).unwrap();
        let (a, _) = st.pending.start(NUVAMA_ID, Utc::now);
        let mut fresh = session("ACC1");
        fresh.auth = "new-auth".into();
        assert_eq!(settle(&st, a, fresh).0, StatusCode::OK);
        let name = SecretName::parse(names::NUVAMA_SESSION_TOKEN).unwrap();
        let stored = st.secrets.get(name).unwrap().unwrap();
        assert!(prism_secrets::ExposeSecret::expose_secret(&stored).contains("new-auth"));
    }

    #[test]
    fn a_declined_account_leaves_the_session_as_it_was() {
        let st = crate::tests::state("k");
        publish(&st, &session("ACC1")).unwrap();
        let (a, _) = st.pending.start(NUVAMA_ID, Utc::now);
        assert_eq!(settle(&st, a, session("ACC2")).0, StatusCode::ACCEPTED);
        assert_eq!(accounts(&st), both("ACC1"));
        assert_eq!(answer(&st, a, "ACC2", false).0, StatusCode::OK);
        assert_eq!(accounts(&st), both("ACC1"));
        let (status, body) = answer(&st, a, "ACC2", true);
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "login_ended");
        assert_eq!(accounts(&st), both("ACC1"));
    }

    #[test]
    fn a_session_swapped_while_you_are_asked_is_not_stored() {
        let st = crate::tests::state("k");
        let (a, _) = st.pending.start(NUVAMA_ID, Utc::now);
        settle(&st, a, session("MINE"));
        settle(&st, a, session("OTHER"));
        let (status, body) = answer(&st, a, "MINE", true);
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "login_changed");
        assert_eq!(accounts(&st), (None, None));
    }

    #[test]
    fn only_a_clear_yes_is_a_yes() {
        let says = |text: &str| {
            let mut out = Vec::new();
            let yes = ask("ACC2", Some("ACC1"), &mut text.as_bytes(), &mut out).unwrap();
            let shown = String::from_utf8(out).unwrap();
            assert!(shown.contains("ACC1") && shown.contains("ACC2"), "{shown}");
            yes
        };
        assert!(says("y\n") && says("YES\r\n"));
        assert!(!says("\n") && !says("n\n") && !says("yep\n") && !says(""));
    }

    /// The command against the engine's own endpoints, on a loopback port.
    async fn followed(st: Shared, login_id: u64, key: &str, typed: &str) -> (bool, String) {
        let app = axum::Router::new()
            .route(
                "/api/v1/login/{broker}",
                axum::routing::post(start).get(progress),
            )
            .route(
                "/api/v1/login/{broker}/confirm",
                axum::routing::post(confirm),
            )
            .with_state(st);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let engine = EngineLogin {
            http: reqwest::Client::new(),
            url: format!("http://{addr}/api/v1/login/{NUVAMA_ID}"),
            key: SecretString::from(key),
        };
        let mut out = Vec::new();
        let done = follow(&engine, login_id, &mut typed.as_bytes(), &mut out).await;
        server.abort();
        let text = String::from_utf8(out).unwrap();
        match done {
            Ok(()) => (true, text),
            Err(e) => (false, format!("{text}{e}")),
        }
    }

    #[tokio::test]
    async fn the_command_follows_a_login_to_its_end() {
        let st: Shared = std::sync::Arc::new(crate::tests::state("k"));
        let (a, _) = st.pending.start(NUVAMA_ID, Utc::now);
        settle(&st, a, session("ACC1"));
        let (ok, text) = followed(st.clone(), a.0, "wrong", "y\n").await;
        assert!(!ok && text.contains("invalid api key"), "{text}");
        let (ok, text) = followed(st.clone(), a.0, "k", "y\n").await;
        assert!(ok && text.contains("The session is stored"), "{text}");
        assert_eq!(accounts(&st), both("ACC1"));

        let (b, _) = st.pending.start(NUVAMA_ID, Utc::now);
        settle(&st, b, session("ACC2"));
        let (ok, text) = followed(st.clone(), b.0, "k", "\n").await;
        assert!(ok && text.contains("Not stored"), "{text}");
        assert_eq!(accounts(&st), both("ACC1"));
        // That login is over.
        let (ok, text) = followed(st.clone(), b.0, "k", "y\n").await;
        assert!(!ok && text.contains("start the login again"), "{text}");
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
