//! Nuvama login: the vendor session from the API key and secret, then the
//! session for the request id.
//!
//! Ported from OpenAlgo's broker/nuvama/api/auth_api.py and the callback in
//! blueprints/brlogin.py (commit 701f303), which follow the official SDK
//! (`APIConnect/login_helper.py`):
//!
//! 1. `POST {login}/accounts/loginvendor/{api_key}/` with `{"pwd": secret}`
//!    answers `msg`, the vendor session, sent as `SourceToken` from then on.
//! 2. `POST {login}/accounts/logindata/` with `{"reqId": request_id}`
//!    answers `data.auth` (the `Authorization` value) and the account in
//!    `data.lgnData.accs`; the `AppIdKey` response header is the app id key
//!    this session uses.
//!
//! Each answer is read by a plain function, so the unit tests run against
//! recorded answers in `testdata/nuvama/` and never reach Nuvama.

use crate::api::{BASE_LOGIN, Headers, INITIAL_APP_ID_KEY};
use crate::session::NuvamaSession;
use chrono::{DateTime, Utc};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fmt;

/// The API Connect app's key and secret, from the keychain. `Debug` never
/// shows them.
#[derive(Debug, Clone)]
pub struct Credentials {
    pub api_key: SecretString,
    pub api_secret: SecretString,
}

/// The one-time id Nuvama's login page sends back. `Debug` never shows it.
pub struct RequestId(SecretString);

impl fmt::Debug for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RequestId([redacted])")
    }
}

impl RequestId {
    /// Reads the id from the callback's query string. Nuvama sends
    /// `request_id`; OpenAlgo also takes `requestId` and `reqId`.
    pub fn from_query(query: &HashMap<String, String>) -> Result<Self, LoginError> {
        ["request_id", "requestId", "reqId"]
            .iter()
            .filter_map(|k| query.get(*k))
            .map(|v| v.trim())
            .find(|v| !v.is_empty())
            .map(|v| Self(SecretString::from(v.to_owned())))
            .ok_or(LoginError::NoRequestId)
    }
}

/// Why a login did not complete. `Display` is the sentence shown to you;
/// [`LoginError::detail`] adds what Nuvama said, for the log. Neither ever
/// holds a credential or token.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LoginError {
    #[error("Nuvama did not send back a request id. Start the login again.")]
    NoRequestId,
    #[error(
        "Nuvama did not accept the API key and secret. Check nuvama.api_key and nuvama.api_secret, then log in again."
    )]
    BadCredentials { detail: String },
    #[error("The Nuvama login link expired before it was used. Log in again.")]
    LinkExpired { detail: String },
    #[error("Nuvama did not complete the login. Log in again.")]
    NotCompleted { detail: String },
    #[error("Nuvama could not be reached to complete the login. Try again.")]
    Unreachable { detail: String },
}

impl LoginError {
    /// What Nuvama answered, for the log.
    pub fn detail(&self) -> &str {
        match self {
            Self::NoRequestId => "no request id in the callback",
            Self::BadCredentials { detail }
            | Self::LinkExpired { detail }
            | Self::NotCompleted { detail }
            | Self::Unreachable { detail } => detail,
        }
    }
}

/// One answer from Nuvama: the HTTP status, the `AppIdKey` response header
/// and the body (`null` when it is not JSON). Recorded answers in
/// `testdata/nuvama/` have this shape. `Debug` shows only the status: the
/// rest holds tokens and account data.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Answer {
    pub status: u16,
    #[serde(default)]
    pub app_id_key: Option<String>,
    pub body: Value,
}

impl fmt::Debug for Answer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Answer")
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

/// What the first call gives the second.
#[derive(Clone)]
pub struct VendorSession {
    source_token: String,
    app_id_key: String,
}

/// Nuvama's own error text: `error.errMsg`, or `msg` on an unsuccessful
/// answer.
fn error_text(body: &Value) -> Option<String> {
    if let Some(m) = body.pointer("/error/errMsg").and_then(Value::as_str) {
        return Some(m.to_owned());
    }
    match body.get("msg").and_then(Value::as_str) {
        Some(m) if says_unsuccessful(body) => Some(m.to_owned()),
        _ => None,
    }
}

fn says_unsuccessful(body: &Value) -> bool {
    body.get("success").and_then(Value::as_bool) == Some(false)
}

fn has_error(body: &Value) -> bool {
    says_unsuccessful(body) || body.get("error").is_some_and(|e| !e.is_null())
}

fn non_blank(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Reads the answer to `loginvendor`.
pub fn read_vendor(a: &Answer) -> Result<VendorSession, LoginError> {
    let source_token = non_blank(a.body.get("msg"));
    match source_token {
        Some(source_token) if a.status == 200 && !has_error(&a.body) => Ok(VendorSession {
            source_token,
            app_id_key: a
                .app_id_key
                .clone()
                .filter(|k| !k.trim().is_empty())
                .unwrap_or_else(|| INITIAL_APP_ID_KEY.to_owned()),
        }),
        _ => Err(LoginError::BadCredentials {
            detail: format!(
                "loginvendor answered {}: {}",
                a.status,
                error_text(&a.body).unwrap_or_else(|| "no session in the answer".into())
            ),
        }),
    }
}

/// Reads the answer to `logindata` into the session to store.
pub fn read_logindata(
    a: &Answer,
    vendor: &VendorSession,
    now: DateTime<Utc>,
) -> Result<NuvamaSession, LoginError> {
    let said = || {
        format!(
            "logindata answered {}: {}",
            a.status,
            error_text(&a.body).unwrap_or_else(|| "no error text".into())
        )
    };
    // Nuvama answers refusals with HTTP 222 and an `error` object; for
    // logindata that means the request id was already used or timed out.
    if a.status == 222 {
        return Err(LoginError::LinkExpired { detail: said() });
    }
    if a.status != 200 || !a.body.is_object() || has_error(&a.body) {
        return Err(LoginError::NotCompleted { detail: said() });
    }
    let auth = non_blank(a.body.pointer("/data/auth"));
    let lgn = a.body.pointer("/data/lgnData");
    let field = |k: &str| non_blank(lgn.and_then(|l| l.pointer(k)));
    // The SDK uses eqAccID, or coAccID for a commodity-only account.
    let account_id = field("/accs/eqAccID").or_else(|| field("/accs/coAccID"));
    let (Some(auth), Some(account_id)) = (auth, account_id) else {
        return Err(LoginError::NotCompleted {
            detail: "logindata answered without a session or an account id".into(),
        });
    };
    Ok(NuvamaSession {
        auth,
        source_token: vendor.source_token.clone(),
        app_id_key: a
            .app_id_key
            .clone()
            .filter(|k| !k.trim().is_empty())
            .unwrap_or_else(|| vendor.app_id_key.clone()),
        account_id,
        account_type: field("/accTyp").unwrap_or_default(),
        logged_in_at: now,
    })
}

/// Replaces every occurrence of a secret in `text` with `[redacted]`, so a
/// message from Nuvama or the HTTP client can be logged. The longest go
/// first, so a secret that holds a shorter one is replaced whole.
pub fn scrub(text: &str, secrets: &[&str]) -> String {
    let mut secrets: Vec<&str> = secrets.iter().copied().filter(|s| !s.is_empty()).collect();
    secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
    secrets
        .iter()
        .fold(text.to_owned(), |t, s| t.replace(s, "[redacted]"))
}

/// Called with each answer (`"loginvendor"`, `"logindata"`), already
/// redacted, to record fixtures.
pub type Recorder<'a> = &'a (dyn Fn(&str, &Answer) + Send + Sync);

async fn post(
    http: &reqwest::Client,
    url: &str,
    headers: Headers<'_>,
    body: &Value,
    secrets: &[&str],
) -> Result<Answer, LoginError> {
    let unreachable = |what: String| LoginError::Unreachable {
        detail: scrub(&what, secrets),
    };
    let headers = headers
        .build()
        .map_err(|_| unreachable("a credential is not a valid header value".into()))?;
    let resp = http
        .post(url)
        .headers(headers)
        .json(body)
        .timeout(std::time::Duration::from_secs(20))
        .send()
        .await
        // The loginvendor URL holds the API key: drop it from the error.
        .map_err(|e| unreachable(e.without_url().to_string()))?;
    let status = resp.status().as_u16();
    let app_id_key = resp
        .headers()
        .get("appidkey")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let text = resp
        .text()
        .await
        .map_err(|e| unreachable(e.without_url().to_string()))?;
    Ok(Answer {
        status,
        app_id_key,
        body: serde_json::from_str(&text).unwrap_or(Value::Null),
    })
}

/// Runs both login calls for `request_id`. The session is dated when
/// Nuvama's answer arrives, so a login that crosses 03:00 IST is not born
/// expired.
pub async fn complete(
    http: &reqwest::Client,
    creds: &Credentials,
    request_id: &RequestId,
    record: Option<Recorder<'_>>,
) -> Result<NuvamaSession, LoginError> {
    let api_key = creds.api_key.expose_secret();
    let secret = creds.api_secret.expose_secret();
    let req_id = request_id.0.expose_secret();
    let secrets = [api_key, secret, req_id];

    let vendor = post(
        http,
        &format!("{BASE_LOGIN}accounts/loginvendor/{api_key}/"),
        Headers {
            source: Some(api_key),
            app_id_key: Some(INITIAL_APP_ID_KEY),
            ..Headers::default()
        },
        &json!({ "pwd": secret }),
        &secrets,
    )
    .await?;
    if let Some(r) = record {
        r("loginvendor", &redact_for_fixture(&vendor, &secrets));
    }
    let vs = read_vendor(&vendor).map_err(|e| scrubbed(e, &secrets))?;

    let secrets = [api_key, secret, req_id, &vs.source_token];

    // The SDK sends this call without the Source header.
    let login = post(
        http,
        &format!("{BASE_LOGIN}accounts/logindata/"),
        Headers {
            source_token: Some(&vs.source_token),
            app_id_key: Some(&vs.app_id_key),
            ..Headers::default()
        },
        &json!({ "reqId": req_id }),
        &secrets,
    )
    .await?;
    if let Some(r) = record {
        r("logindata", &redact_for_fixture(&login, &secrets));
    }
    read_logindata(&login, &vs, Utc::now()).map_err(|e| scrubbed(e, &secrets))
}

fn scrubbed(e: LoginError, secrets: &[&str]) -> LoginError {
    let s = |d: String| scrub(&d, secrets);
    match e {
        LoginError::NoRequestId => LoginError::NoRequestId,
        LoginError::BadCredentials { detail } => LoginError::BadCredentials { detail: s(detail) },
        LoginError::LinkExpired { detail } => LoginError::LinkExpired { detail: s(detail) },
        LoginError::NotCompleted { detail } => LoginError::NotCompleted { detail: s(detail) },
        LoginError::Unreachable { detail } => LoginError::Unreachable { detail: s(detail) },
    }
}

/// An answer made safe to commit as a fixture: every string and number is
/// replaced, except the few fields the tests read for their meaning
/// (account type, error codes and messages, `success`). Those are scrubbed
/// of `secrets`, in case Nuvama echoes one in a message. Booleans and the
/// shape stay.
pub fn redact_for_fixture(a: &Answer, secrets: &[&str]) -> Answer {
    const KEEP: &[&str] = &["accTyp", "errCd", "errMsg", "success"];
    fn walk(key: Option<&str>, v: &Value, secrets: &[&str]) -> Value {
        if key.is_some_and(|k| KEEP.contains(&k)) {
            return match v {
                Value::String(s) => Value::String(scrub(s, secrets)),
                Value::Array(_) | Value::Object(_) => walk(None, v, secrets),
                other => other.clone(),
            };
        }
        match v {
            Value::String(_) => Value::String(format!("REDACTED-{}", key.unwrap_or("item"))),
            Value::Number(_) => json!(0),
            Value::Array(items) => {
                Value::Array(items.iter().map(|i| walk(key, i, secrets)).collect())
            }
            Value::Object(m) => Value::Object(
                m.iter()
                    .map(|(k, v)| (k.clone(), walk(Some(k), v, secrets)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }
    Answer {
        status: a.status,
        app_id_key: a.app_id_key.as_ref().map(|_| "REDACTED-app-id-key".into()),
        body: walk(None, &a.body, secrets),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::tests::utc;

    pub(crate) fn fixture(name: &str) -> Answer {
        let path = format!(
            "{}/../../testdata/nuvama/{name}.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
        serde_json::from_str(&text).unwrap()
    }

    fn query(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn the_callback_is_parsed() {
        let id = RequestId::from_query(&query(&[("request_id", "abc123")])).unwrap();
        assert_eq!(id.0.expose_secret(), "abc123");
        let id = RequestId::from_query(&query(&[("reqId", " r2 ")])).unwrap();
        assert_eq!(id.0.expose_secret(), "r2");
        assert_eq!(
            RequestId::from_query(&query(&[("request_id", " ")])).unwrap_err(),
            LoginError::NoRequestId
        );
        assert_eq!(
            RequestId::from_query(&query(&[])).unwrap_err(),
            LoginError::NoRequestId
        );
        assert!(!format!("{id:?}").contains("r2"));
    }

    #[test]
    fn a_recorded_login_makes_a_session() {
        let vendor = read_vendor(&fixture("loginvendor")).unwrap();
        let login = fixture("logindata");
        let s = read_logindata(&login, &vendor, utc("2026-12-21T03:15:00Z")).unwrap();
        assert_eq!(s.source_token, vendor.source_token);
        assert!(!s.auth.is_empty());
        assert!(!s.account_id.is_empty());
        // The session's own app id key wins over the vendor call's.
        assert_eq!(Some(&s.app_id_key), login.app_id_key.as_ref());
        assert_eq!(s.logged_in_at, utc("2026-12-21T03:15:00Z"));
    }

    #[test]
    fn a_wrong_secret_is_bad_credentials() {
        let e = read_vendor(&fixture("loginvendor_bad_secret"))
            .err()
            .unwrap();
        assert!(matches!(e, LoginError::BadCredentials { .. }), "{e:?}");
        assert!(e.detail().contains("loginvendor answered"));
    }

    #[test]
    fn success_false_is_a_refusal() {
        let refused = Answer {
            status: 200,
            app_id_key: None,
            body: json!({"success": false, "msg": "Invalid API key or secret"}),
        };
        let e = read_vendor(&refused).err().unwrap();
        assert!(matches!(e, LoginError::BadCredentials { .. }), "{e:?}");
        assert!(e.detail().contains("Invalid API key or secret"));

        let vendor = read_vendor(&fixture("loginvendor")).unwrap();
        let mut login = fixture("logindata");
        login.body["success"] = json!(false);
        assert!(matches!(
            read_logindata(&login, &vendor, utc("2026-12-21T03:15:00Z")),
            Err(LoginError::NotCompleted { .. })
        ));
    }

    #[test]
    fn a_used_request_id_is_an_expired_link() {
        let vendor = read_vendor(&fixture("loginvendor")).unwrap();
        let e = read_logindata(
            &fixture("logindata_expired"),
            &vendor,
            utc("2026-12-21T03:15:00Z"),
        )
        .unwrap_err();
        assert!(matches!(e, LoginError::LinkExpired { .. }), "{e:?}");
    }

    #[test]
    fn an_answer_without_an_account_is_refused() {
        let vendor = read_vendor(&fixture("loginvendor")).unwrap();
        let mut a = fixture("logindata");
        a.body["data"]["lgnData"]["accs"] = json!({});
        assert!(matches!(
            read_logindata(&a, &vendor, utc("2026-12-21T03:15:00Z")),
            Err(LoginError::NotCompleted { .. })
        ));
        let not_json = Answer {
            status: 200,
            app_id_key: None,
            body: Value::Null,
        };
        assert!(read_vendor(&not_json).is_err());
    }

    #[test]
    fn tokens_are_redacted() {
        let text = "bad key KEY-1234 with secret SECRET-99 and id REQ-7";
        let out = scrub(text, &["KEY-1234", "SECRET-99", "REQ-7", ""]);
        assert_eq!(
            out,
            "bad key [redacted] with secret [redacted] and id [redacted]"
        );
        assert_eq!(scrub("pin a1b", &["a1b"]), "pin [redacted]");
        assert_eq!(
            scrub("key KEY-1234", &["KEY", "KEY-1234"]),
            "key [redacted]"
        );
        let e = scrubbed(
            LoginError::NotCompleted {
                detail: "logindata answered 200: token TOK-0001 refused".into(),
            },
            &["TOK-0001"],
        );
        assert!(!e.detail().contains("TOK-0001"));
        assert!(!e.to_string().contains("TOK-0001"));
        let creds = Credentials {
            api_key: SecretString::from("KEY-1234"),
            api_secret: SecretString::from("SECRET-99"),
        };
        let shown = format!("{creds:?}");
        assert!(!shown.contains("KEY-1234") && !shown.contains("SECRET-99"));
    }

    #[test]
    fn fixtures_are_redacted_but_keep_their_meaning() {
        let a = Answer {
            status: 200,
            app_id_key: Some("eyJreal".into()),
            body: json!({
                "data": {
                    "auth": "real-auth",
                    "lgnData": {"accTyp": "EQ", "accs": {"eqAccID": "ACC123"}, "mob": 9876543210u64},
                    "list": ["x"],
                    "ok": true
                },
                "error": {"errCd": "E1", "errMsg": "fine, KEY-1234"}
            }),
        };
        let r = redact_for_fixture(&a, &["KEY-1234"]);
        let text = serde_json::to_string(&r).unwrap();
        for leaked in [
            "eyJreal",
            "real-auth",
            "ACC123",
            "9876543210",
            "\"x\"",
            "KEY-1234",
        ] {
            assert!(!text.contains(leaked), "{text}");
        }
        assert_eq!(r.body["data"]["lgnData"]["accTyp"], "EQ");
        assert_eq!(r.body["error"]["errMsg"], "fine, [redacted]");
        assert_eq!(format!("{a:?}"), "Answer { status: 200, .. }");
        assert_eq!(r.body["data"]["ok"], true);
        assert_eq!(r.body["data"]["auth"], "REDACTED-auth");
        assert_eq!(r.status, 200);
    }
}
