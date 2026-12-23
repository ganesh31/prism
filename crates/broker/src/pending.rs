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
//! The binding cannot tell whose login a callback carries: another website,
//! or an older tab, can send its own. So a session for an account you have
//! not used before is held here, in memory only ([`PendingLogins::hold`]),
//! until you confirm its account ([`PendingLogins::confirm`]). It goes when
//! the pending login does.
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

/// Why a confirmation was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ConfirmRefused {
    #[error(transparent)]
    Ended(#[from] CallbackRefused),
    /// No session is held, or not the one you were shown.
    #[error("the login to confirm has changed; check the account again")]
    Changed,
}

/// Which started login a callback was checked against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoginAttempt(pub u64);

/// How far a started login has come. `T` is what the caller reads from the
/// held session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginProgress<T> {
    /// No callback has completed yet.
    Waiting,
    /// A session is held until you confirm its account.
    Confirm(T),
    /// The session is stored and in use.
    Done,
}

struct Pending<S> {
    attempt: LoginAttempt,
    started: DateTime<Utc>,
    held: Option<S>,
}

struct Inner<S> {
    last_attempt: u64,
    by_broker: HashMap<&'static str, Pending<S>>,
    /// The last login that succeeded, per broker.
    done: HashMap<&'static str, LoginAttempt>,
}

/// Pending logins, at most one per broker. `S` is a broker session.
pub struct PendingLogins<S> {
    inner: Mutex<Inner<S>>,
}

impl<S> Default for PendingLogins<S> {
    fn default() -> Self {
        Self {
            inner: Mutex::new(Inner {
                last_attempt: 0,
                by_broker: HashMap::new(),
                done: HashMap::new(),
            }),
        }
    }
}

impl<S> PendingLogins<S> {
    /// Records a login for `broker` started now, replacing an earlier one.
    /// Returns which one it is and when it stops being accepted.
    pub fn start(
        &self,
        broker: &'static str,
        clock: impl FnOnce() -> DateTime<Utc>,
    ) -> (LoginAttempt, DateTime<Utc>) {
        let mut inner = self.lock();
        let now = clock();
        inner.last_attempt += 1;
        let attempt = LoginAttempt(inner.last_attempt);
        inner.by_broker.insert(
            broker,
            Pending {
                attempt,
                started: now,
                held: None,
            },
        );
        (attempt, now + PENDING_LOGIN_TTL)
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
        broker: &'static str,
        attempt: LoginAttempt,
        clock: impl FnOnce() -> DateTime<Utc>,
        publish: impl FnOnce() -> Result<T, E>,
    ) -> Result<Result<T, E>, CallbackRefused> {
        let mut inner = self.lock();
        same(&mut inner, broker, attempt, clock())?;
        let published = publish();
        if published.is_ok() {
            inner.by_broker.remove(broker);
            inner.done.insert(broker, attempt);
        }
        Ok(published)
    }

    /// Keeps `session` until you confirm its account, if `attempt` is still
    /// the pending login. A later callback's session replaces it.
    pub fn hold(
        &self,
        broker: &str,
        attempt: LoginAttempt,
        clock: impl FnOnce() -> DateTime<Utc>,
        session: S,
    ) -> Result<(), CallbackRefused> {
        let mut inner = self.lock();
        same(&mut inner, broker, attempt, clock())?.held = Some(session);
        Ok(())
    }

    /// Like [`PendingLogins::commit`], for the held session. `shown` says
    /// whether it is the one you confirmed: another callback may have
    /// replaced it since you were asked.
    pub fn confirm<T, E>(
        &self,
        broker: &'static str,
        attempt: LoginAttempt,
        clock: impl FnOnce() -> DateTime<Utc>,
        shown: impl FnOnce(&S) -> bool,
        publish: impl FnOnce(&S) -> Result<T, E>,
    ) -> Result<Result<T, E>, ConfirmRefused> {
        let mut inner = self.lock();
        let pending = same(&mut inner, broker, attempt, clock())?;
        let held = pending
            .held
            .as_ref()
            .filter(|s| shown(s))
            .ok_or(ConfirmRefused::Changed)?;
        let published = publish(held);
        if published.is_ok() {
            inner.by_broker.remove(broker);
            inner.done.insert(broker, attempt);
        }
        Ok(published)
    }

    /// Ends the pending login `attempt` and drops the session it holds.
    pub fn cancel(
        &self,
        broker: &str,
        attempt: LoginAttempt,
        clock: impl FnOnce() -> DateTime<Utc>,
    ) -> Result<(), CallbackRefused> {
        let mut inner = self.lock();
        same(&mut inner, broker, attempt, clock())?;
        inner.by_broker.remove(broker);
        Ok(())
    }

    /// How far `attempt` has come; `view` reads the held session.
    pub fn progress<T>(
        &self,
        broker: &str,
        attempt: LoginAttempt,
        clock: impl FnOnce() -> DateTime<Utc>,
        view: impl FnOnce(&S) -> T,
    ) -> Result<LoginProgress<T>, CallbackRefused> {
        let mut inner = self.lock();
        if inner.done.get(broker) == Some(&attempt) {
            return Ok(LoginProgress::Done);
        }
        let pending = same(&mut inner, broker, attempt, clock())?;
        Ok(match &pending.held {
            Some(s) => LoginProgress::Confirm(view(s)),
            None => LoginProgress::Waiting,
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner<S>> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The broker's pending login if it is still fresh; a stale one is removed.
fn current<S>(
    inner: &mut Inner<S>,
    broker: &str,
    now: DateTime<Utc>,
) -> Result<LoginAttempt, CallbackRefused> {
    let p = inner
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

/// The broker's pending login if it is `attempt` and still fresh.
fn same<'a, S>(
    inner: &'a mut Inner<S>,
    broker: &str,
    attempt: LoginAttempt,
    now: DateTime<Utc>,
) -> Result<&'a mut Pending<S>, CallbackRefused> {
    // Compared before the age check, which removes a stale entry: this
    // attempt must never remove a newer login.
    if inner
        .by_broker
        .get(broker)
        .is_some_and(|p| p.attempt != attempt)
    {
        return Err(CallbackRefused::Replaced);
    }
    current(inner, broker, now)?;
    inner
        .by_broker
        .get_mut(broker)
        .ok_or(CallbackRefused::NoPendingLogin)
}

/// Started at most [`PENDING_LOGIN_TTL`] ago; a time before the start (a
/// clock moved back) is not trusted.
fn fresh(started: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    now >= started && now - started <= PENDING_LOGIN_TTL
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A session is an account name here.
    type Logins = PendingLogins<&'static str>;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().into()
    }

    /// Check and commit in one go.
    fn take(p: &Logins, broker: &'static str, now: DateTime<Utc>) -> Result<(), CallbackRefused> {
        let attempt = p.check(broker, || now)?;
        p.commit(broker, attempt, || now, || Ok::<_, ()>(()))
            .map(|r| r.unwrap())
    }

    #[test]
    fn an_earlier_callback_cannot_use_up_a_newer_login() {
        let p = Logins::default();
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
        let p = Logins::default();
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
        let p = Logins::default();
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
        let p = Logins::default();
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
        let p = Logins::default();
        assert_eq!(
            take(&p, "nuvama", at("2026-12-21T03:15:00Z")),
            Err(CallbackRefused::NoPendingLogin)
        );
    }

    #[test]
    fn the_first_callback_uses_it_up() {
        let p = Logins::default();
        let (_, expires) = p.start("nuvama", || at("2026-12-21T03:15:00Z"));
        assert_eq!(expires, at("2026-12-21T03:25:00Z"));
        assert_eq!(take(&p, "nuvama", at("2026-12-21T03:16:00Z")), Ok(()));
        assert_eq!(
            take(&p, "nuvama", at("2026-12-21T03:16:01Z")),
            Err(CallbackRefused::NoPendingLogin)
        );
    }

    #[test]
    fn a_stale_one_is_refused_and_removed() {
        let p = Logins::default();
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
        let p = Logins::default();
        p.start("nuvama", || at("2026-12-21T03:15:00Z"));
        assert_eq!(
            take(&p, "nuvama", at("2026-12-21T03:14:00Z")),
            Err(CallbackRefused::Stale)
        );
    }

    #[test]
    fn a_check_leaves_it_in_place_until_taken() {
        let p = Logins::default();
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
        let p = Logins::default();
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
        let p = Logins::default();
        p.start("nuvama", || at("2026-12-21T03:15:00Z"));
        assert_eq!(
            take(&p, "dhan", at("2026-12-21T03:16:00Z")),
            Err(CallbackRefused::NoPendingLogin)
        );
        assert_eq!(take(&p, "nuvama", at("2026-12-21T03:16:00Z")), Ok(()));
    }

    const T0: &str = "2026-12-21T03:15:00Z";
    const T1: &str = "2026-12-21T03:16:00Z";
    const LATE: &str = "2026-12-21T03:25:01Z";

    fn progress(
        p: &Logins,
        a: LoginAttempt,
        now: &str,
    ) -> Result<LoginProgress<&'static str>, CallbackRefused> {
        p.progress("nuvama", a, || at(now), |s| *s)
    }

    /// Confirms `account`; the answer is what was published.
    fn confirm(
        p: &Logins,
        a: LoginAttempt,
        account: &str,
        now: &str,
    ) -> Result<&'static str, ConfirmRefused> {
        p.confirm(
            "nuvama",
            a,
            || at(now),
            |s| *s == account,
            |s| Ok::<_, ()>(*s),
        )
        .map(|r| r.unwrap())
    }

    #[test]
    fn a_held_session_is_published_only_once_confirmed() {
        let p = Logins::default();
        let (a, _) = p.start("nuvama", || at(T0));
        assert_eq!(progress(&p, a, T1), Ok(LoginProgress::Waiting));
        assert_eq!(confirm(&p, a, "ACC1", T1), Err(ConfirmRefused::Changed));
        p.hold("nuvama", a, || at(T1), "ACC1").unwrap();
        assert_eq!(progress(&p, a, T1), Ok(LoginProgress::Confirm("ACC1")));
        assert_eq!(confirm(&p, a, "ACC1", T1), Ok("ACC1"));
        assert_eq!(progress(&p, a, T1), Ok(LoginProgress::Done));
        // Used up: neither another callback nor another confirmation.
        assert_eq!(
            p.hold("nuvama", a, || at(T1), "ACC2"),
            Err(CallbackRefused::NoPendingLogin)
        );
        assert_eq!(
            confirm(&p, a, "ACC1", T1),
            Err(ConfirmRefused::Ended(CallbackRefused::NoPendingLogin))
        );
    }

    #[test]
    fn confirming_one_account_never_publishes_another() {
        let p = Logins::default();
        let (a, _) = p.start("nuvama", || at(T0));
        p.hold("nuvama", a, || at(T1), "MINE").unwrap();
        // Another callback arrives while you are being asked.
        p.hold("nuvama", a, || at(T1), "OTHER").unwrap();
        assert_eq!(confirm(&p, a, "MINE", T1), Err(ConfirmRefused::Changed));
        assert_eq!(progress(&p, a, T1), Ok(LoginProgress::Confirm("OTHER")));
    }

    #[test]
    fn a_held_session_ends_with_its_login() {
        let ended = |r| Err::<&str, _>(ConfirmRefused::Ended(r));
        let p = Logins::default();
        let (a, _) = p.start("nuvama", || at(T0));
        p.hold("nuvama", a, || at(T1), "ACC1").unwrap();
        assert_eq!(p.cancel("nuvama", a, || at(T1)), Ok(()));
        assert_eq!(
            confirm(&p, a, "ACC1", T1),
            ended(CallbackRefused::NoPendingLogin)
        );
        // Not confirmed in time.
        let (b, _) = p.start("nuvama", || at(T0));
        p.hold("nuvama", b, || at(T1), "ACC1").unwrap();
        assert_eq!(confirm(&p, b, "ACC1", LATE), ended(CallbackRefused::Stale));
        // A newer login replaces it, and the old one cannot end the new.
        let (c, _) = p.start("nuvama", || at(T0));
        p.hold("nuvama", c, || at(T1), "ACC1").unwrap();
        let (d, _) = p.start("nuvama", || at(T1));
        assert_eq!(confirm(&p, c, "ACC1", T1), ended(CallbackRefused::Replaced));
        assert_eq!(
            p.cancel("nuvama", c, || at(T1)),
            Err(CallbackRefused::Replaced)
        );
        assert_eq!(progress(&p, d, T1), Ok(LoginProgress::Waiting));
    }

    #[test]
    fn a_failed_publish_keeps_the_held_session() {
        let p = Logins::default();
        let (a, _) = p.start("nuvama", || at(T0));
        p.hold("nuvama", a, || at(T1), "ACC1").unwrap();
        let failed = p.confirm("nuvama", a, || at(T1), |_| true, |_| Err::<(), _>("locked"));
        assert_eq!(failed, Ok(Err("locked")));
        assert_eq!(confirm(&p, a, "ACC1", T1), Ok("ACC1"));
    }
}
