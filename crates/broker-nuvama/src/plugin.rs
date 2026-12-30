//! The Nuvama plugin: whether you are logged in, the stored session, and
//! the 401 that ends it. Live ticks and history use the session.

use crate::NUVAMA_ID;
use crate::api::{self, Headers};
use crate::history::{HistoryRecorder, NuvamaHistory};
use crate::login::{self, Credentials, LoginError, Recorder, RequestId};
use crate::session::NuvamaSession;
use crate::stream::{FeedStatus, NuvamaFeed, QuoteRecorder};
use chrono::{DateTime, Utc};
use prism_broker::{
    BrokerError, BrokerPlugin, BrokerResult, Capabilities, HistorySource, MarketData,
    SessionStatus, SymbolMap,
};
use prism_core::{Instrument, InstrumentKey};
use reqwest::header::HeaderMap;
use secrecy::ExposeSecret;
use serde_json::Value;
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// The session in use. One lock holds all of it, so a 401 and a new login
/// cannot mix.
struct Current {
    session: Option<NuvamaSession>,
    /// Set by a 401, until the next login.
    expired: bool,
    id: SessionId,
    /// Here, so a login or a 401 reaches the feed under the same lock.
    feed: Option<Arc<NuvamaFeed>>,
}

/// Which login a call was sent with, so a late 401 ends only that session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionId(u64);

/// Everything a call to Nuvama needs, shared with [`NuvamaHistory`].
pub(crate) struct Account {
    creds: Option<Credentials>,
    current: RwLock<Current>,
    /// Nuvama's own HTTP client: no state shared with another broker
    /// (docs/adr/0005).
    pub(crate) http: reqwest::Client,
}

pub struct NuvamaPlugin {
    account: Arc<Account>,
    history: Option<Arc<NuvamaHistory>>,
}

impl NuvamaPlugin {
    /// `creds` are the engine's `nuvama.api_key` and `nuvama.api_secret`;
    /// `stored` is `nuvama.session_token`, if any. A stored session that is
    /// damaged or from an older format is ignored.
    pub fn new(creds: Option<Credentials>, stored: Option<&str>) -> Self {
        let session = stored.and_then(NuvamaSession::from_json);
        Self {
            account: Arc::new(Account {
                creds,
                current: RwLock::new(Current {
                    session,
                    expired: false,
                    id: SessionId(0),
                    feed: None,
                }),
                http: reqwest::Client::new(),
            }),
            history: None,
        }
    }

    /// Adds live ticks, connected while there is a current session and a
    /// symbol to subscribe to. `tokens` gives Nuvama's streaming symbols;
    /// `in_session` says whether an instrument's market is open, when
    /// silence means a broken feed. Needs a tokio runtime.
    pub fn with_feed(
        self,
        tokens: Arc<dyn SymbolMap>,
        in_session: impl Fn(&InstrumentKey, DateTime<Utc>) -> bool + Send + Sync + 'static,
        record: Option<QuoteRecorder>,
    ) -> Self {
        let feed = NuvamaFeed::start(tokens, in_session, record);
        let mut current = self.account.write();
        if let (Some(_), Some(s)) = (&self.account.creds, &current.session) {
            feed.use_session(s);
        }
        current.feed = Some(Arc::new(feed));
        drop(current);
        self
    }

    /// Adds candle history. `lookup` finds an instrument in the symbol
    /// master.
    pub fn with_history(
        mut self,
        lookup: impl Fn(&InstrumentKey) -> Option<Instrument> + Send + Sync + 'static,
        record: Option<HistoryRecorder>,
    ) -> Self {
        let history = NuvamaHistory::new(self.account.clone(), lookup, record);
        self.history = Some(Arc::new(history));
        self
    }

    /// The status at `now`: Not set up without an API key and secret,
    /// Logged in with a current session that has not seen a 401, Expired
    /// otherwise.
    pub fn status_at(&self, now: DateTime<Utc>) -> SessionStatus {
        if self.account.creds.is_none() {
            return SessionStatus::NotSetUp;
        }
        if self.account.read().usable(now).is_some() {
            SessionStatus::LoggedIn
        } else {
            SessionStatus::Expired
        }
    }

    /// How the live feed's connection stands; idle without a feed.
    pub fn feed_status(&self) -> FeedStatus {
        let account = self.account.read();
        let feed = account.feed.as_ref();
        feed.map_or(FeedStatus::Idle, |f| *f.status().borrow())
    }

    pub(crate) fn account(&self) -> &Account {
        &self.account
    }

    /// The login in use, or `None` without a current one.
    pub fn session_id(&self) -> Option<SessionId> {
        let current = self.account.read();
        let ready = self.account.creds.is_some() && current.usable(Utc::now()).is_some();
        ready.then_some(current.id)
    }

    /// The login page to open, or `None` when Nuvama is not set up.
    pub fn login_page_url(&self) -> Option<String> {
        self.account
            .creds
            .as_ref()
            .map(|c| api::login_page_url(c.api_key.expose_secret()))
    }

    /// Exchanges the callback's request id for a session. The caller stores
    /// it and then calls [`NuvamaPlugin::install`]. A refusal here, 401
    /// included, leaves the current session as it is: neither call sends
    /// it, and a junk callback must not end a working session.
    pub async fn complete_login(
        &self,
        request_id: &RequestId,
        record: Option<Recorder<'_>>,
    ) -> Result<NuvamaSession, LoginError> {
        let Some(creds) = &self.account.creds else {
            return Err(LoginError::BadCredentials {
                detail: "nuvama.api_key or nuvama.api_secret is not set".into(),
            });
        };
        login::complete(&self.account.http, creds, request_id, record).await
    }

    /// Starts using a new session.
    pub fn install(&self, session: NuvamaSession) {
        let mut current = self.account.write();
        if let Some(feed) = &current.feed {
            feed.use_session(&session);
        }
        current.session = Some(session);
        current.expired = false;
        current.id.0 += 1;
    }

    /// The account id for `{userid}` path segments.
    pub fn account_id(&self) -> Option<String> {
        self.account
            .read()
            .session
            .as_ref()
            .map(|s| s.account_id.clone())
    }

    /// See [`Account::auth_headers`].
    pub fn auth_headers(&self, now: DateTime<Utc>) -> BrokerResult<(SessionId, HeaderMap)> {
        self.account.auth_headers(now)
    }

    /// See [`Account::read_response`].
    pub fn read_response(
        &self,
        sent_with: SessionId,
        status: u16,
        body: Value,
    ) -> BrokerResult<Value> {
        self.account.read_response(sent_with, status, body)
    }
}

impl Account {
    /// The two that go into a request's address.
    pub(crate) fn account_id_and_type(&self) -> BrokerResult<(String, String)> {
        let current = self.read();
        let session = current.session.as_ref().ok_or(BrokerError::Unauthorized)?;
        Ok((session.account_id.clone(), session.account_type.clone()))
    }

    /// The headers an authenticated call sends, or `Unauthorized` without a
    /// current session. The id goes to [`Account::read_response`] with
    /// the answer.
    pub fn auth_headers(&self, now: DateTime<Utc>) -> BrokerResult<(SessionId, HeaderMap)> {
        let current = self.read();
        let (Some(creds), Some(s)) = (&self.creds, current.usable(now)) else {
            return Err(BrokerError::Unauthorized);
        };
        let headers = Headers {
            authorization: Some(&s.auth),
            source: Some(creds.api_key.expose_secret()),
            source_token: Some(&s.source_token),
            app_id_key: Some(&s.app_id_key),
        }
        .build()
        .map_err(|_| BrokerError::Decode("a stored session value is not a valid header".into()))?;
        Ok((current.id, headers))
    }

    /// Reads the answer to a call sent with session `sent_with`. A 401 marks
    /// Nuvama Expired until you log in again, unless you already have: a
    /// late answer to an older session says nothing about the new one.
    pub fn read_response(
        &self,
        sent_with: SessionId,
        status: u16,
        body: Value,
    ) -> BrokerResult<Value> {
        self.note_401(sent_with, status);
        read_response(status, body).map_err(|e| match e {
            BrokerError::Rejected(m) => BrokerError::Rejected(self.scrub(&m)),
            BrokerError::Network(m) => BrokerError::Network(self.scrub(&m)),
            other => other,
        })
    }

    /// The status and text of the answer to a call sent with `sent_with`. A
    /// 401 counts once its status is in, even if the text never arrives.
    pub(crate) async fn read_text(
        &self,
        sent_with: SessionId,
        answer: reqwest::Response,
    ) -> BrokerResult<(u16, String)> {
        let status = answer.status().as_u16();
        self.note_401(sent_with, status);
        let text = answer
            .text()
            .await
            .map_err(|e| BrokerError::Network(e.without_url().to_string()))?;
        Ok((status, text))
    }

    fn note_401(&self, sent_with: SessionId, status: u16) {
        if status != 401 {
            return;
        }
        let mut current = self.write();
        if current.id == sent_with && !current.expired {
            current.expired = true;
            if let Some(feed) = &current.feed {
                feed.end_session();
            }
            tracing::warn!("Nuvama answered 401: the session has expired, log in again");
        }
    }

    /// `text` from Nuvama without this account's keys and session values.
    pub(crate) fn scrub(&self, text: &str) -> String {
        let current = self.read();
        let mut secrets = Vec::new();
        if let Some(c) = &self.creds {
            secrets.extend([c.api_key.expose_secret(), c.api_secret.expose_secret()]);
        }
        if let Some(s) = &current.session {
            secrets.extend([&*s.auth, &*s.source_token, &*s.app_id_key, &*s.account_id]);
        }
        login::scrub(text, &secrets)
    }

    fn read(&self) -> RwLockReadGuard<'_, Current> {
        self.current.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> RwLockWriteGuard<'_, Current> {
        self.current.write().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Current {
    /// The session, if it can still be used at `now`.
    fn usable(&self, now: DateTime<Utc>) -> Option<&NuvamaSession> {
        self.session
            .as_ref()
            .filter(|s| !self.expired && s.is_current(now))
    }
}

/// How a Nuvama answer is read. Nuvama refuses with HTTP 222 and an `error`
/// object, so a 2xx is not enough on its own. A server error is a
/// `Network` error: the request may still have taken effect. An answer
/// without an `errMsg` is not quoted: it may hold account data.
pub fn read_response(status: u16, body: Value) -> BrokerResult<Value> {
    let error = || {
        body.pointer("/error/errMsg")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| "no error text in the answer".into())
    };
    match status {
        401 => Err(BrokerError::Unauthorized),
        429 => Err(BrokerError::RateLimited),
        200 if body.get("error").is_none_or(Value::is_null) => Ok(body),
        200..=299 => Err(BrokerError::Rejected(error())),
        500..=599 => Err(BrokerError::Network(format!(
            "Nuvama server error {status}: {}",
            error()
        ))),
        _ => Err(BrokerError::Rejected(format!("{status}: {}", error()))),
    }
}

impl BrokerPlugin for NuvamaPlugin {
    fn id(&self) -> &'static str {
        NUVAMA_ID
    }

    fn display_name(&self) -> &'static str {
        "Nuvama"
    }

    /// Data only in the MVP (no Nuvama orders).
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            live_data: self.account.read().feed.is_some(),
            history: self.history.is_some(),
            ..Capabilities::default()
        }
    }

    fn market_data(&self) -> Option<Arc<dyn MarketData>> {
        self.account.read().feed.clone().map(|f| f as _)
    }

    fn history(&self) -> Option<Arc<dyn HistorySource>> {
        self.history.clone().map(|h| h as _)
    }

    fn session_status(&self) -> SessionStatus {
        self.status_at(Utc::now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::tests::{session, utc};
    use secrecy::SecretString;
    use serde_json::json;

    fn creds() -> Credentials {
        Credentials {
            api_key: SecretString::from("the-api-key"),
            api_secret: SecretString::from("the-secret"),
        }
    }

    #[test]
    fn not_set_up_without_credentials() {
        let p = NuvamaPlugin::new(None, None);
        assert_eq!(
            p.status_at(utc("2026-12-21T04:00:00Z")),
            SessionStatus::NotSetUp
        );
        assert!(p.login_page_url().is_none());
    }

    #[test]
    fn a_stored_session_logs_in_until_it_runs_out() {
        let stored = session("2026-12-21T03:15:00Z").to_json();
        let p = NuvamaPlugin::new(Some(creds()), Some(&stored));
        assert_eq!(
            p.status_at(utc("2026-12-21T04:00:00Z")),
            SessionStatus::LoggedIn
        );
        assert_eq!(
            p.status_at(utc("2026-12-21T21:30:00Z")),
            SessionStatus::Expired
        );
        assert!(p.auth_headers(utc("2026-12-21T21:30:00Z")).is_err());

        let damaged = NuvamaPlugin::new(Some(creds()), Some("not json"));
        assert_eq!(
            damaged.status_at(utc("2026-12-21T04:00:00Z")),
            SessionStatus::Expired
        );
    }

    #[test]
    fn a_401_gives_expired_until_the_next_login() {
        let p = NuvamaPlugin::new(Some(creds()), None);
        let now = utc("2026-12-21T04:00:00Z");
        assert_eq!(p.status_at(now), SessionStatus::Expired);
        p.install(session("2026-12-21T03:15:00Z"));
        assert_eq!(p.status_at(now), SessionStatus::LoggedIn);
        let (id, _) = p.auth_headers(now).unwrap();
        assert!(p.read_response(id, 200, json!({"data": {}})).is_ok());

        let err = p.read_response(id, 401, json!({"error": {"errMsg": "Session expired"}}));
        assert!(matches!(err, Err(BrokerError::Unauthorized)));
        assert_eq!(p.status_at(now), SessionStatus::Expired);
        assert!(matches!(
            p.auth_headers(now),
            Err(BrokerError::Unauthorized)
        ));

        p.install(session("2026-12-21T03:20:00Z"));
        assert_eq!(p.status_at(now), SessionStatus::LoggedIn);
    }

    #[tokio::test]
    async fn live_data_comes_with_the_feed() {
        let p = NuvamaPlugin::new(Some(creds()), None);
        assert!(!p.capabilities().live_data && p.market_data().is_none());
        let tokens = Arc::new(std::collections::HashMap::<InstrumentKey, String>::new());
        let p = p.with_feed(tokens, |_, _| false, None);
        assert!(p.capabilities().live_data && !p.capabilities().orders);
        assert_eq!(p.market_data().unwrap().id(), NUVAMA_ID);
    }

    #[test]
    fn a_late_401_leaves_the_new_session_alone() {
        let p = NuvamaPlugin::new(Some(creds()), None);
        let now = utc("2026-12-21T04:00:00Z");
        p.install(session("2026-12-21T03:15:00Z"));
        let (old, _) = p.auth_headers(now).unwrap();
        p.install(session("2026-12-21T03:20:00Z"));

        let err = p.read_response(old, 401, Value::Null);
        assert!(matches!(err, Err(BrokerError::Unauthorized)));
        assert_eq!(p.status_at(now), SessionStatus::LoggedIn);
    }

    #[tokio::test]
    async fn a_401_counts_even_if_its_text_never_arrives() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", server.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut socket, _) = server.accept().await.unwrap();
            let _ = socket.read(&mut [0; 4096]).await;
            // Ten bytes promised, then the connection closes.
            let head = b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 10\r\n\r\n";
            socket.write_all(head).await.unwrap();
        });
        let p = NuvamaPlugin::new(Some(creds()), None);
        let now = utc("2026-12-21T04:00:00Z");
        p.install(session("2026-12-21T03:15:00Z"));
        let (id, _) = p.auth_headers(now).unwrap();
        let answer = p.account.http.get(url).send().await.unwrap();
        let read = p.account.read_text(id, answer).await;
        assert!(matches!(read, Err(BrokerError::Network(_))), "{read:?}");
        assert_eq!(p.status_at(now), SessionStatus::Expired);
    }

    #[tokio::test]
    async fn a_401_stops_the_feed_until_the_next_login() {
        let tokens = Arc::new(std::collections::HashMap::<InstrumentKey, String>::new());
        let p = NuvamaPlugin::new(Some(creds()), None).with_feed(tokens, |_, _| false, None);
        let feed_on = || p.account.read().feed.as_ref().unwrap().has_session();
        let now = utc("2026-12-21T04:00:00Z");
        p.install(session("2026-12-21T03:15:00Z"));
        let (old, _) = p.auth_headers(now).unwrap();
        p.install(session("2026-12-21T03:20:00Z"));

        // A late 401 for the older session leaves the feed alone.
        let _ = p.read_response(old, 401, Value::Null);
        assert!(feed_on());
        let (id, _) = p.auth_headers(now).unwrap();
        let _ = p.read_response(id, 401, Value::Null);
        assert!(!feed_on());
        p.install(session("2026-12-21T03:25:00Z"));
        assert!(feed_on());
    }

    #[test]
    fn an_answer_without_error_text_is_not_quoted() {
        for status in [222, 400, 503] {
            let e = read_response(status, json!({"data": {"auth": "TOK-0001"}})).unwrap_err();
            assert!(!format!("{e} {e:?}").contains("TOK-0001"), "{e:?}");
        }
    }

    #[test]
    fn answers_are_read_like_openalgo() {
        assert!(matches!(
            read_response(222, json!({"error": {"errCd": "E", "errMsg": "No data"}})),
            Err(BrokerError::Rejected(m)) if m == "No data"
        ));
        assert!(matches!(
            read_response(200, json!({"error": {"errMsg": "bad"}})),
            Err(BrokerError::Rejected(_))
        ));
        assert!(matches!(
            read_response(503, Value::Null),
            Err(BrokerError::Network(_))
        ));
        assert!(matches!(
            read_response(429, Value::Null),
            Err(BrokerError::RateLimited)
        ));
    }

    #[test]
    fn auth_headers_carry_the_session_and_hide_it() {
        let p = NuvamaPlugin::new(Some(creds()), None);
        p.install(session("2026-12-21T03:15:00Z"));
        let (_, h) = p.auth_headers(utc("2026-12-21T04:00:00Z")).unwrap();
        assert_eq!(h["authorization"], "auth-value");
        assert_eq!(h["source"], "the-api-key");
        assert_eq!(h["sourcetoken"], "source-token-value");
        assert_eq!(h["appidkey"], "app-id-key-value");
        let shown = format!("{h:?}");
        assert!(!shown.contains("auth-value") && !shown.contains("the-api-key"));
        assert_eq!(p.account_id().as_deref(), Some("ACC1"));
    }
}
