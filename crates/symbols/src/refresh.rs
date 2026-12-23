//! When the symbol master is downloaded again.
//!
//! OpenAlgo's rule (utils/auth_utils.py, `should_download_master_contract`,
//! at commit 701f303): the exchanges publish the day's list before 08:00
//! IST, so a copy downloaded before the most recent 08:00 IST is stale.

use chrono::{DateTime, Duration, NaiveTime, Utc};
use prism_core::ist;

/// The daily cutoff, in IST.
pub fn cutoff_time() -> NaiveTime {
    NaiveTime::from_hms_opt(8, 0, 0).expect("08:00 is a valid time")
}

/// The most recent 08:00 IST at or before `now`.
pub fn latest_cutoff(now: DateTime<Utc>) -> DateTime<Utc> {
    let local = now.with_timezone(&ist());
    let today = local
        .date_naive()
        .and_time(cutoff_time())
        .and_local_timezone(ist())
        .single()
        .expect("IST has no gaps");
    let at = if local >= today {
        today
    } else {
        today - Duration::days(1)
    };
    at.with_timezone(&Utc)
}

/// The next 08:00 IST strictly after `now`.
pub fn next_cutoff(now: DateTime<Utc>) -> DateTime<Utc> {
    latest_cutoff(now) + Duration::days(1)
}

/// How long to wait before the next download, given when the stored copy
/// was downloaded: until the first cutoff after it, or nothing if that has
/// passed (or there is no copy). Worked out from the stored time, not from
/// when the scheduler happens to run, so a pause across 08:00 IST cannot
/// skip a day.
pub fn wait_for_next(last: Option<DateTime<Utc>>, now: DateTime<Utc>) -> std::time::Duration {
    match last {
        None => std::time::Duration::ZERO,
        Some(l) => (next_cutoff(l) - now).to_std().unwrap_or_default(),
    }
}

/// A download is due when there is none, or the last one came before the
/// most recent cutoff.
pub fn is_due(last: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
    last.is_none_or(|l| l < latest_cutoff(now))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().into()
    }

    #[test]
    fn cutoff_is_08_00_ist() {
        // 08:00 IST is 02:30 UTC.
        assert_eq!(
            latest_cutoff(utc("2026-12-21T03:00:00Z")),
            utc("2026-12-21T02:30:00Z")
        );
        assert_eq!(
            latest_cutoff(utc("2026-12-21T02:29:59Z")),
            utc("2026-12-20T02:30:00Z")
        );
        assert_eq!(
            next_cutoff(utc("2026-12-21T02:30:00Z")),
            utc("2026-12-22T02:30:00Z")
        );
    }

    #[test]
    fn the_wait_runs_from_the_stored_download_time() {
        // Downloaded 07:59 IST; the scheduler only gets to run at 08:01.
        let last = utc("2026-12-21T02:29:00Z");
        assert_eq!(
            wait_for_next(Some(last), utc("2026-12-21T02:31:00Z")),
            std::time::Duration::ZERO
        );
        // Downloaded 08:01 IST: wait until 08:00 IST tomorrow.
        let last = utc("2026-12-21T02:31:00Z");
        assert_eq!(
            wait_for_next(Some(last), last),
            std::time::Duration::from_secs(24 * 3600 - 60)
        );
        assert_eq!(wait_for_next(None, last), std::time::Duration::ZERO);
    }

    #[test]
    fn due_after_each_cutoff() {
        let yesterday_9am = utc("2026-12-20T03:30:00Z");
        // At 07:59 IST the next day, yesterday's 09:00 copy is still good.
        assert!(!is_due(Some(yesterday_9am), utc("2026-12-21T02:29:00Z")));
        // From 08:00 IST it is stale.
        assert!(is_due(Some(yesterday_9am), utc("2026-12-21T02:30:00Z")));
        // A copy from 07:30 IST today is from before today's cutoff.
        assert!(is_due(
            Some(utc("2026-12-21T02:00:00Z")),
            utc("2026-12-21T04:00:00Z")
        ));
        assert!(is_due(None, utc("2026-12-21T04:00:00Z")));
    }
}
