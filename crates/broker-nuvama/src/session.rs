//! A Nuvama session: the values every authenticated call sends, and how
//! long it lasts.
//!
//! Stored in the keychain as JSON under `nuvama.session_token`. Like
//! OpenAlgo (`SESSION_EXPIRY_TIME`, default 03:00), a session counts as
//! current until the next 03:00 IST after the login; a 401 from Nuvama
//! ends it earlier.

use chrono::{DateTime, Duration, FixedOffset, NaiveTime, Utc};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Sessions end at this IST time each day.
pub fn expiry_time() -> NaiveTime {
    NaiveTime::from_hms_opt(3, 0, 0).expect("03:00 is a valid time")
}

fn ist() -> FixedOffset {
    FixedOffset::east_opt(5 * 3600 + 30 * 60).expect("+05:30 is a valid offset")
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NuvamaSession {
    /// `Authorization` header: `data.auth` from `/accounts/logindata`.
    pub auth: String,
    /// `SourceToken` header: `msg` from `/accounts/loginvendor`.
    pub source_token: String,
    /// `AppIdKey` header: the one the login answer returned.
    pub app_id_key: String,
    /// The account id for `{userid}` path segments.
    pub account_id: String,
    pub account_type: String,
    pub logged_in_at: DateTime<Utc>,
}

/// Never prints the session values.
impl fmt::Debug for NuvamaSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NuvamaSession")
            .field("account_type", &self.account_type)
            .field("logged_in_at", &self.logged_in_at)
            .finish_non_exhaustive()
    }
}

impl NuvamaSession {
    /// The first 03:00 IST after the login.
    pub fn expires_at(&self) -> DateTime<Utc> {
        let local = self.logged_in_at.with_timezone(&ist());
        let same_day = local
            .date_naive()
            .and_time(expiry_time())
            .and_local_timezone(ist())
            .single()
            .expect("IST has no gaps");
        let at = if local < same_day {
            same_day
        } else {
            same_day + Duration::days(1)
        };
        at.with_timezone(&Utc)
    }

    pub fn is_current(&self, now: DateTime<Utc>) -> bool {
        now < self.expires_at()
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("a session always serializes")
    }

    /// A stored session, or `None` when the stored value is not a complete
    /// one (an older format, or damaged): the trader logs in again.
    pub fn from_json(s: &str) -> Option<Self> {
        let s: Self = serde_json::from_str(s).ok()?;
        let complete = [&s.auth, &s.source_token, &s.app_id_key, &s.account_id]
            .iter()
            .all(|v| !v.trim().is_empty());
        complete.then_some(s)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn utc(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().into()
    }

    pub(crate) fn session(at: &str) -> NuvamaSession {
        NuvamaSession {
            auth: "auth-value".into(),
            source_token: "source-token-value".into(),
            app_id_key: "app-id-key-value".into(),
            account_id: "ACC1".into(),
            account_type: "EQ".into(),
            logged_in_at: utc(at),
        }
    }

    #[test]
    fn a_session_lasts_until_the_next_03_00_ist() {
        // Logged in 08:45 IST on 21 Dec (03:15 UTC): good until 03:00 IST on
        // 22 Dec (21:30 UTC on 21 Dec).
        let s = session("2026-12-21T03:15:00Z");
        assert_eq!(s.expires_at(), utc("2026-12-21T21:30:00Z"));
        assert!(s.is_current(utc("2026-12-21T21:29:59Z")));
        assert!(!s.is_current(utc("2026-12-21T21:30:00Z")));
        // Logged in 01:00 IST: ends 03:00 IST the same morning.
        let early = session("2026-12-20T19:30:00Z");
        assert_eq!(early.expires_at(), utc("2026-12-20T21:30:00Z"));
    }

    #[test]
    fn stored_form_round_trips_and_rejects_partial_ones() {
        let s = session("2026-12-21T03:15:00Z");
        assert_eq!(NuvamaSession::from_json(&s.to_json()), Some(s.clone()));
        let mut blank = s.clone();
        blank.auth = " ".into();
        assert_eq!(NuvamaSession::from_json(&blank.to_json()), None);
        // OpenAlgo's ":::"-packed token is not read.
        assert_eq!(NuvamaSession::from_json("a:::b:::c:::d:::e:::f"), None);
    }

    #[test]
    fn debug_hides_the_session_values() {
        let shown = format!("{:?}", session("2026-12-21T03:15:00Z"));
        for secret in [
            "auth-value",
            "source-token-value",
            "app-id-key-value",
            "ACC1",
        ] {
            assert!(!shown.contains(secret), "{shown}");
        }
    }
}
