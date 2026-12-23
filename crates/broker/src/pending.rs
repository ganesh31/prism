//! One-time pending logins (docs/adr/0005, amended in M2).
//!
//! Starting a broker's login records a pending login for that broker, valid
//! for [`PENDING_LOGIN_TTL`]. The broker's callback is accepted only while
//! one exists ([`PendingLogins::check`]), and the first login whose session
//! is stored uses it up ([`PendingLogins::commit`]), so a stale or repeated
//! redirect can never write a session. A callback that fails leaves it in
//! place, so a junk request from another page cannot spoil your login. A
//! callback counts only for the login it was checked against: starting
//! another one in the meantime refuses it.
//!
//! Each method takes the clock and reads it once it holds the lock. A time
//! read before waiting for the lock could be older than a login started in
//! the meantime, which would then be taken for stale and removed.
//!
//! Nuvama echoes no `state` parameter, so the binding is held here, in the
//! engine's memory, rather than in the redirect.

use chrono::{DateTime, Duration, Utc};
use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

/// How long a started login waits for its callback.
pub const PENDING_LOGIN_TTL: Duration = Duration::minutes(10);

/// Why a callback was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CallbackRefused {
    /// No login was started, or one already succeeded.
    #[error("no login is waiting for this broker; start the login again")]
    NoPendingLogin,
    /// The login was started more than 10 minutes ago.
    #[error("the login was started more than 10 minutes ago; start it again")]
    Stale,
    /// Another login was started while this one was completing.
    #[error("another login was started after this one; finish that one instead")]
    Replaced,
}

/// Which started login a callback was checked against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoginAttempt(u64);

#[derive(Debug, Clone, Copy)]
struct Pending {
    attempt: LoginAttempt,
    started: DateTime<Utc>,
}

#[derive(Debug, Default)]
struct Inner {
    last_attempt: u64,
    by_broker: HashMap<&'static str, Pending>,
}

/// Pending logins, at most one per broker.
#[derive(Debug, Default)]
pub struct PendingLogins {
    inner: Mutex<Inner>,
}

impl PendingLogins {
    /// Records a login for `broker` started now, replacing an earlier one.
    /// Returns when it stops being accepted.
    pub fn start(
        &self,
        broker: &'static str,
        clock: impl FnOnce() -> DateTime<Utc>,
    ) -> DateTime<Utc> {
        let mut inner = self.lock();
        let now = clock();
        inner.last_attempt += 1;
        let attempt = LoginAttempt(inner.last_attempt);
        inner.by_broker.insert(
            broker,
            Pending {
                attempt,
                started: now,
            },
        );
        now + PENDING_LOGIN_TTL
    }

    /// Whether a callback for `broker` is accepted now, leaving the pending
    /// login in place. Answers with the attempt to give to
    /// [`PendingLogins::commit`]. A stale one is removed, so it can never
    /// be accepted later.
    pub fn check(
        &self,
        broker: &str,
        clock: impl FnOnce() -> DateTime<Utc>,
    ) -> Result<LoginAttempt, CallbackRefused> {
        let mut inner = self.lock();
        current(&mut inner, broker, clock())
    }

    /// Runs `publish` (store the session and start using it) if `attempt`
    /// is still the pending login, and uses it up only when `publish`
    /// succeeds. The lock is held throughout, so two logins can never
    /// interleave their storing and installing; `publish` must not call
    /// back into this.
    pub fn commit<T, E>(
        &self,
        broker: &str,
        attempt: LoginAttempt,
        clock: impl FnOnce() -> DateTime<Utc>,
        publish: impl FnOnce() -> Result<T, E>,
    ) -> Result<Result<T, E>, CallbackRefused> {
        let mut inner = self.lock();
        // Compared before the age check, which removes a stale entry: this
        // callback must never remove a newer login.
        match inner.by_broker.get(broker) {
            Some(p) if p.attempt != attempt => return Err(CallbackRefused::Replaced),
            _ => current(&mut inner, broker, clock())?,
        };
        let published = publish();
        if published.is_ok() {
            inner.by_broker.remove(broker);
        }
        Ok(published)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The broker's pending login if it is still fresh; a stale one is removed.
fn current(
    inner: &mut Inner,
    broker: &str,
    now: DateTime<Utc>,
) -> Result<LoginAttempt, CallbackRefused> {
    let p = *inner
        .by_broker
        .get(broker)
        .ok_or(CallbackRefused::NoPendingLogin)?;
    if fresh(p.started, now) {
        Ok(p.attempt)
    } else {
        inner.by_broker.remove(broker);
        Err(CallbackRefused::Stale)
    }
}

/// Started at most [`PENDING_LOGIN_TTL`] ago; a time before the start (a
/// clock moved back) is not trusted.
fn fresh(started: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    now >= started && now - started <= PENDING_LOGIN_TTL
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().into()
    }

    /// Check and commit in one go.
    fn take(p: &PendingLogins, broker: &str, now: DateTime<Utc>) -> Result<(), CallbackRefused> {
        let attempt = p.check(broker, || now)?;
        p.commit(broker, attempt, || now, || Ok::<_, ()>(()))
            .map(|r| r.unwrap())
    }

    #[test]
    fn an_earlier_callback_cannot_use_up_a_newer_login() {
        let p = PendingLogins::default();
        let now = at("2026-12-21T03:16:00Z");
        p.start("nuvama", || at("2026-12-21T03:15:00Z"));
        let first = p.check("nuvama", || now).unwrap();
        p.start("nuvama", || now);
        let mut ran = false;
        let refused = p.commit(
            "nuvama",
            first,
            || now,
            || {
                ran = true;
                Ok::<_, ()>(())
            },
        );
        assert_eq!(refused, Err(CallbackRefused::Replaced));
        assert!(!ran);
        assert_eq!(take(&p, "nuvama", now), Ok(()));
    }

    #[test]
    fn a_login_started_after_the_commit_time_was_read_survives() {
        let p = PendingLogins::default();
        let read = at("2026-12-21T03:16:00Z");
        p.start("nuvama", || at("2026-12-21T03:15:00Z"));
        let first = p.check("nuvama", || read).unwrap();
        let newer = at("2026-12-21T03:16:01Z");
        p.start("nuvama", || newer);
        let refused = p.commit("nuvama", first, || read, || Ok::<_, ()>(()));
        assert_eq!(refused, Err(CallbackRefused::Replaced));
        assert_eq!(take(&p, "nuvama", newer), Ok(()));
    }

    #[test]
    fn the_clock_is_read_under_the_lock() {
        let p = PendingLogins::default();
        // Nobody can start a newer login between the reading and its use.
        let clock = || {
            assert!(p.inner.try_lock().is_err(), "clock read without the lock");
            at("2026-12-21T03:16:00Z")
        };
        p.start("nuvama", clock);
        let attempt = p.check("nuvama", clock).unwrap();
        let done = p.commit("nuvama", attempt, clock, || Ok::<_, ()>(()));
        assert_eq!(done, Ok(Ok(())));
    }

    #[test]
    fn a_failed_publish_leaves_it_in_place() {
        let p = PendingLogins::default();
        let now = at("2026-12-21T03:16:00Z");
        p.start("nuvama", || now);
        let attempt = p.check("nuvama", || now).unwrap();
        let failed = p.commit(
            "nuvama",
            attempt,
            || now,
            || Err::<(), _>("keychain locked"),
        );
        assert_eq!(failed, Ok(Err("keychain locked")));
        assert_eq!(p.check("nuvama", || now), Ok(attempt));
    }

    #[test]
    fn no_login_started_is_refused() {
        let p = PendingLogins::default();
        assert_eq!(
            take(&p, "nuvama", at("2026-12-21T03:15:00Z")),
            Err(CallbackRefused::NoPendingLogin)
        );
    }

    #[test]
    fn the_first_callback_uses_it_up() {
        let p = PendingLogins::default();
        let expires = p.start("nuvama", || at("2026-12-21T03:15:00Z"));
        assert_eq!(expires, at("2026-12-21T03:25:00Z"));
        assert_eq!(take(&p, "nuvama", at("2026-12-21T03:16:00Z")), Ok(()));
        assert_eq!(
            take(&p, "nuvama", at("2026-12-21T03:16:01Z")),
            Err(CallbackRefused::NoPendingLogin)
        );
    }

    #[test]
    fn a_stale_one_is_refused_and_removed() {
        let p = PendingLogins::default();
        p.start("nuvama", || at("2026-12-21T03:15:00Z"));
        assert_eq!(take(&p, "nuvama", at("2026-12-21T03:25:00Z")), Ok(()));
        p.start("nuvama", || at("2026-12-21T03:15:00Z"));
        assert_eq!(
            take(&p, "nuvama", at("2026-12-21T03:25:01Z")),
            Err(CallbackRefused::Stale)
        );
        assert_eq!(
            take(&p, "nuvama", at("2026-12-21T03:16:00Z")),
            Err(CallbackRefused::NoPendingLogin)
        );
    }

    #[test]
    fn a_clock_moved_back_is_not_trusted() {
        let p = PendingLogins::default();
        p.start("nuvama", || at("2026-12-21T03:15:00Z"));
        assert_eq!(
            take(&p, "nuvama", at("2026-12-21T03:14:00Z")),
            Err(CallbackRefused::Stale)
        );
    }

    #[test]
    fn a_check_leaves_it_in_place_until_taken() {
        let p = PendingLogins::default();
        p.start("nuvama", || at("2026-12-21T03:15:00Z"));
        assert_eq!(
            p.check("nuvama", || at("2026-12-21T03:16:00Z")).map(drop),
            Ok(())
        );
        assert_eq!(
            p.check("nuvama", || at("2026-12-21T03:17:00Z")).map(drop),
            Ok(())
        );
        assert_eq!(take(&p, "nuvama", at("2026-12-21T03:18:00Z")), Ok(()));
        assert_eq!(
            p.check("nuvama", || at("2026-12-21T03:18:01Z")),
            Err(CallbackRefused::NoPendingLogin)
        );
    }

    #[test]
    fn a_stale_check_removes_it() {
        let p = PendingLogins::default();
        p.start("nuvama", || at("2026-12-21T03:15:00Z"));
        assert_eq!(
            p.check("nuvama", || at("2026-12-21T03:25:01Z")),
            Err(CallbackRefused::Stale)
        );
        assert_eq!(
            p.check("nuvama", || at("2026-12-21T03:16:00Z")),
            Err(CallbackRefused::NoPendingLogin)
        );
    }

    #[test]
    fn brokers_are_kept_apart() {
        let p = PendingLogins::default();
        p.start("nuvama", || at("2026-12-21T03:15:00Z"));
        assert_eq!(
            take(&p, "dhan", at("2026-12-21T03:16:00Z")),
            Err(CallbackRefused::NoPendingLogin)
        );
        assert_eq!(take(&p, "nuvama", at("2026-12-21T03:16:00Z")), Ok(()));
    }
}
