//! The Nuvama plugin: whether you are logged in, the stored session, and
//! the 401 that ends it. Live ticks (P-08) and history (P-09) build on it.

use crate::NUVAMA_ID;
use crate::api::{self, Headers};
use crate::login::{self, Credentials, LoginError, Recorder, RequestId};
use crate::session::NuvamaSession;
use chrono::{DateTime, Utc};
use prism_broker::{
    BrokerError, BrokerPlugin, BrokerResult, Capabilities, SessionFlag, SessionStatus,
};
use reqwest::header::HeaderMap;
use secrecy::ExposeSecret;
use serde_json::Value;
use std::sync::{PoisonError, RwLock};

pub struct NuvamaPlugin {
    creds: Option<Credentials>,
    session: RwLock<Option<NuvamaSession>>,
    /// `Expired` after a 401, until the next login.
    flag: SessionFlag,
    /// Nuvama's own HTTP client: no state shared with another broker
    /// (docs/adr/0005).
    http: reqwest::Client,
}

impl NuvamaPlugin {
    /// `creds` are the engine's `nuvama.api_key` and `nuvama.api_secret`;
    /// `stored` is `nuvama.session_token`, if any. A stored session that is
    /// damaged or from an older format is ignored.
    pub fn new(creds: Option<Credentials>, stored: Option<&str>) -> Self {
        let session = stored.and_then(NuvamaSession::from_json);
        Self {
            creds,
            session: RwLock::new(session),
            flag: SessionFlag::new(SessionStatus::LoggedIn),
            http: reqwest::Client::new(),
        }
    }

    /// The status at `now`: Not set up without an API key and secret,
    /// Logged in with a current session that has not seen a 401, Expired
    /// otherwise.
    pub fn status_at(&self, now: DateTime<Utc>) -> SessionStatus {
        if self.creds.is_none() {
            return SessionStatus::NotSetUp;
        }
        let current = self.read().as_ref().is_some_and(|s| s.is_current(now));
        if current && self.flag.get() == SessionStatus::LoggedIn {
            SessionStatus::LoggedIn
        } else {
            SessionStatus::Expired
        }
    }

    /// The login page to open, or `None` when Nuvama is not set up.
    pub fn login_page_url(&self) -> Option<String> {
        self.creds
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
        let Some(creds) = &self.creds else {
            return Err(LoginError::BadCredentials {
                detail: "nuvama.api_key or nuvama.api_secret is not set".into(),
            });
        };
        login::complete(&self.http, creds, request_id, record).await
    }

    /// Starts using a new session.
    pub fn install(&self, session: NuvamaSession) {
        *self.session.write().unwrap_or_else(PoisonError::into_inner) = Some(session);
        self.flag.set(SessionStatus::LoggedIn);
    }

    /// The headers an authenticated call sends, or `Unauthorized` without a
    /// current session.
    pub fn auth_headers(&self, now: DateTime<Utc>) -> BrokerResult<HeaderMap> {
        if self.status_at(now) != SessionStatus::LoggedIn {
            return Err(BrokerError::Unauthorized);
        }
        let (Some(creds), Some(s)) = (&self.creds, self.read().clone()) else {
            return Err(BrokerError::Unauthorized);
        };
        Headers {
            authorization: Some(&s.auth),
            source: Some(creds.api_key.expose_secret()),
            source_token: Some(&s.source_token),
            app_id_key: Some(&s.app_id_key),
        }
        .build()
        .map_err(|_| BrokerError::Decode("a stored session value is not a valid header".into()))
    }

    /// The account id for `{userid}` path segments.
    pub fn account_id(&self) -> Option<String> {
        self.read().as_ref().map(|s| s.account_id.clone())
    }

    /// Reads the answer to an authenticated call. A 401 marks Nuvama
    /// Expired until you log in again.
    pub fn read_response(&self, status: u16, body: Value) -> BrokerResult<Value> {
        if status == 401 {
            self.flag.set(SessionStatus::Expired);
            tracing::warn!("Nuvama answered 401: the session has expired, log in again");
        }
        read_response(status, body)
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Option<NuvamaSession>> {
        self.session.read().unwrap_or_else(PoisonError::into_inner)
    }
}

/// How a Nuvama answer is read. Nuvama refuses with HTTP 222 and an `error`
/// object, so a 2xx is not enough on its own. A server error is a
/// `Network` error: the request may still have taken effect.
pub fn read_response(status: u16, body: Value) -> BrokerResult<Value> {
    let error = || {
        body.pointer("/error/errMsg")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| body.to_string())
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

    /// Data only in the MVP (no Nuvama orders). Live data and history are
    /// turned on as P-08 and P-09 add their adapters.
    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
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
        assert!(p.read_response(200, json!({"data": {}})).is_ok());

        let err = p.read_response(401, json!({"error": {"errMsg": "Session expired"}}));
        assert!(matches!(err, Err(BrokerError::Unauthorized)));
        assert_eq!(p.status_at(now), SessionStatus::Expired);
        assert!(matches!(
            p.auth_headers(now),
            Err(BrokerError::Unauthorized)
        ));

        p.install(session("2026-12-21T03:20:00Z"));
        assert_eq!(p.status_at(now), SessionStatus::LoggedIn);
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
        let h = p.auth_headers(utc("2026-12-21T04:00:00Z")).unwrap();
        assert_eq!(h["authorization"], "auth-value");
        assert_eq!(h["source"], "the-api-key");
        assert_eq!(h["sourcetoken"], "source-token-value");
        assert_eq!(h["appidkey"], "app-id-key-value");
        let shown = format!("{h:?}");
        assert!(!shown.contains("auth-value") && !shown.contains("the-api-key"));
        assert_eq!(p.account_id().as_deref(), Some("ACC1"));
    }
}
