//! One-time pending logins (docs/adr/0005, amended in M2).
//!
//! Starting a broker's login records a pending login for that broker, valid
//! for [`PENDING_LOGIN_TTL`]. The broker's callback is accepted only while
//! one exists, and the first callback uses it up, so a stale, repeated or
//! crafted redirect can never write a session. Nuvama echoes no `state`
//! parameter, so the binding is held here, in the engine's memory, rather
//! than in the redirect.

use chrono::{DateTime, Duration, Utc};
use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

/// How long a started login waits for its callback.
pub const PENDING_LOGIN_TTL: Duration = Duration::minutes(10);

/// Why a callback was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CallbackRefused {
    /// No login was started, or its callback already came.
    #[error("no login is waiting for this broker; start the login again")]
    NoPendingLogin,
    /// The login was started more than 10 minutes ago.
    #[error("the login was started more than 10 minutes ago; start it again")]
    Stale,
}

/// Pending logins, at most one per broker.
#[derive(Debug, Default)]
pub struct PendingLogins {
    started: Mutex<HashMap<&'static str, DateTime<Utc>>>,
}

impl PendingLogins {
    /// Records a login for `broker` started at `now`, replacing an earlier
    /// one. Returns when it stops being accepted.
    pub fn start(&self, broker: &'static str, now: DateTime<Utc>) -> DateTime<Utc> {
        self.lock().insert(broker, now);
        now + PENDING_LOGIN_TTL
    }

    /// Uses up the pending login for `broker`. A stale one is removed too,
    /// so it can never be accepted later.
    pub fn take(&self, broker: &str, now: DateTime<Utc>) -> Result<(), CallbackRefused> {
        let started = self
            .lock()
            .remove(broker)
            .ok_or(CallbackRefused::NoPendingLogin)?;
        if now < started || now - started > PENDING_LOGIN_TTL {
            return Err(CallbackRefused::Stale);
        }
        Ok(())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<&'static str, DateTime<Utc>>> {
        self.started.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().into()
    }

    #[test]
    fn no_login_started_is_refused() {
        let p = PendingLogins::default();
        assert_eq!(
            p.take("nuvama", at("2026-12-21T03:15:00Z")),
            Err(CallbackRefused::NoPendingLogin)
        );
    }

    #[test]
    fn the_first_callback_uses_it_up() {
        let p = PendingLogins::default();
        let expires = p.start("nuvama", at("2026-12-21T03:15:00Z"));
        assert_eq!(expires, at("2026-12-21T03:25:00Z"));
        assert_eq!(p.take("nuvama", at("2026-12-21T03:16:00Z")), Ok(()));
        assert_eq!(
            p.take("nuvama", at("2026-12-21T03:16:01Z")),
            Err(CallbackRefused::NoPendingLogin)
        );
    }

    #[test]
    fn a_stale_one_is_refused_and_removed() {
        let p = PendingLogins::default();
        p.start("nuvama", at("2026-12-21T03:15:00Z"));
        assert_eq!(p.take("nuvama", at("2026-12-21T03:25:00Z")), Ok(()));
        p.start("nuvama", at("2026-12-21T03:15:00Z"));
        assert_eq!(
            p.take("nuvama", at("2026-12-21T03:25:01Z")),
            Err(CallbackRefused::Stale)
        );
        assert_eq!(
            p.take("nuvama", at("2026-12-21T03:16:00Z")),
            Err(CallbackRefused::NoPendingLogin)
        );
    }

    #[test]
    fn a_clock_moved_back_is_not_trusted() {
        let p = PendingLogins::default();
        p.start("nuvama", at("2026-12-21T03:15:00Z"));
        assert_eq!(
            p.take("nuvama", at("2026-12-21T03:14:00Z")),
            Err(CallbackRefused::Stale)
        );
    }

    #[test]
    fn brokers_are_kept_apart() {
        let p = PendingLogins::default();
        p.start("nuvama", at("2026-12-21T03:15:00Z"));
        assert_eq!(
            p.take("dhan", at("2026-12-21T03:16:00Z")),
            Err(CallbackRefused::NoPendingLogin)
        );
        assert_eq!(p.take("nuvama", at("2026-12-21T03:16:00Z")), Ok(()));
    }
}
