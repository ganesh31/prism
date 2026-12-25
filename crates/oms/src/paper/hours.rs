//! When paper does what, for an instrument and a day.
//!
//! The 15:15 square-off and the early stop of an index contract on its
//! expiry day are ported from OpenAlgo (AGPL-3.0,
//! <https://github.com/marketcalls/openalgo>, commit cc07ae8):
//! `sandbox/squareoff_manager.py` and `services/contract_session.py`.

use chrono::{DateTime, Days, Duration, NaiveDate, NaiveTime, Utc};
use prism_core::{InstrumentKey, ist, ist_date};
use prism_feed::MarketHours;
use std::sync::Arc;

const fn time(h: u32, m: u32) -> NaiveTime {
    NaiveTime::from_hms_opt(h, m, 0).expect("a time of day")
}

/// The paper day starts here, and orders are taken from here on.
const DAY_START: NaiveTime = time(9, 0);
const SQUARE_OFF: NaiveTime = time(15, 15);
/// In a session that does not include 15:15.
const SQUARE_OFF_BEFORE_CLOSE: Duration = Duration::minutes(15);
/// An index future or option stops here on its own expiry day.
const EXPIRY_CLOSE: NaiveTime = time(15, 30);

fn ist_time(date: NaiveDate, time: NaiveTime) -> DateTime<Utc> {
    let at = date.and_time(time).and_local_timezone(ist()).single();
    at.expect("IST has no gaps").to_utc()
}

/// The paper day `now` is in: it starts at 09:00 IST.
pub fn paper_day(now: DateTime<Utc>) -> NaiveDate {
    ist_date(now - DAY_START.signed_duration_since(NaiveTime::MIN))
}

/// 09:00 IST on `date`.
pub(super) fn day_start(date: NaiveDate) -> DateTime<Utc> {
    ist_time(date, DAY_START)
}

/// One instrument's session on one day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DayTimes {
    pub open: DateTime<Utc>,
    /// MIS positions are closed from here on.
    pub square_off: DateTime<Utc>,
    pub close: DateTime<Utc>,
}

type Expiry = dyn Fn(&InstrumentKey) -> Option<NaiveDate> + Send + Sync;

/// The market calendar as the paper broker needs it.
#[derive(Clone)]
pub struct PaperHours {
    hours: Arc<MarketHours>,
    expiry: Arc<Expiry>,
}

impl PaperHours {
    /// `expiry` gives a contract's expiry date, `None` for anything else.
    /// Every contract is taken for an index contract, as in the MVP.
    pub fn new(
        hours: Arc<MarketHours>,
        expiry: impl Fn(&InstrumentKey) -> Option<NaiveDate> + Send + Sync + 'static,
    ) -> Self {
        Self {
            hours,
            expiry: Arc::new(expiry),
        }
    }

    /// `None` on a day without a session, and after the contract's expiry
    /// day.
    pub fn day(&self, key: &InstrumentKey, date: NaiveDate) -> Option<DayTimes> {
        let (open, mut close) = self.hours.session_on(key, date)?;
        match (self.expiry)(key) {
            Some(expiry) if expiry < date => return None,
            Some(expiry) if expiry == date => close = close.min(ist_time(date, EXPIRY_CLOSE)),
            _ => {}
        }
        let usual = ist_time(date, SQUARE_OFF);
        let square_off = if open <= usual && usual < close {
            usual
        } else {
            close - SQUARE_OFF_BEFORE_CLOSE
        };
        Some(DayTimes {
            open,
            square_off,
            close,
        })
    }

    /// Whether a new order is taken: from 09:00 IST on a day with a session
    /// until its close.
    pub fn takes_orders(&self, key: &InstrumentKey, now: DateTime<Utc>) -> bool {
        let date = ist_date(now);
        self.day(key, date)
            .is_some_and(|t| day_start(date) <= now && now < t.close)
    }

    /// When the contract stops trading for good: the close of its expiry
    /// day, or the end of that day if it has no session. `None` if it never
    /// expires.
    pub fn expires(&self, key: &InstrumentKey) -> Option<DateTime<Utc>> {
        let date = (self.expiry)(key)?;
        Some(match self.day(key, date) {
            Some(times) => times.close,
            None => ist_time(date + Days::new(1), NaiveTime::MIN),
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use prism_calendar::Calendar;
    use prism_core::Exchange;

    /// A December 2026 IST time as UTC.
    pub fn dec(day: u32, h: u32, m: u32, s: u32) -> DateTime<Utc> {
        at(2026, 12, day, h, m, s)
    }

    fn at(y: i32, mo: u32, day: u32, h: u32, m: u32, s: u32) -> DateTime<Utc> {
        let date = NaiveDate::from_ymd_opt(y, mo, day).unwrap();
        ist_time(date, NaiveTime::from_hms_opt(h, m, s).unwrap())
    }

    pub fn day(d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, d).unwrap()
    }

    pub fn infy() -> InstrumentKey {
        InstrumentKey::new(Exchange::Nse, "INFY")
    }

    /// An index contract of the 29 December 2026 expiry: `29DEC26` or a
    /// later one by its symbol.
    pub fn nfo(symbol: &str) -> InstrumentKey {
        InstrumentKey::new(Exchange::Nfo, symbol)
    }

    fn with(calendar: Calendar) -> PaperHours {
        PaperHours::new(Arc::new(MarketHours::new(calendar)), |k| {
            if k.symbol.contains("29DEC26") {
                NaiveDate::from_ymd_opt(2026, 12, 29)
            } else if k.symbol.contains("26JAN27") {
                NaiveDate::from_ymd_opt(2027, 1, 26)
            } else {
                None
            }
        })
    }

    pub fn hours() -> PaperHours {
        with(Calendar::nse())
    }

    /// Christmas Eve 2026 as an evening session, 18:15 to 19:15.
    pub fn evening() -> PaperHours {
        let text = r#"
years = [2026]
[[regular]]
from = 2026-01-01
cash = ["09:15", "15:30"]
fno = ["09:15", "15:45"]
source = "test"
[[special]]
date = 2026-12-24
name = "Evening"
cash = ["18:15", "19:15"]
fno = ["18:15", "19:15"]
source = "test"
"#;
        with(Calendar::parse(text).unwrap())
    }

    #[test]
    fn a_normal_day() {
        let h = hours();
        let cash = DayTimes {
            open: dec(24, 9, 15, 0),
            square_off: dec(24, 15, 15, 0),
            close: dec(24, 15, 30, 0),
        };
        assert_eq!(h.day(&infy(), day(24)), Some(cash));
        let fno = DayTimes {
            close: dec(24, 15, 45, 0),
            ..cash
        };
        assert_eq!(h.day(&nfo("NIFTY29DEC26FUT"), day(24)), Some(fno));
        assert_eq!(h.day(&infy(), day(25)), None);
    }

    #[test]
    fn an_index_contract_stops_at_1530_on_its_expiry_day() {
        let h = hours();
        let near = nfo("NIFTY29DEC26FUT");
        assert_eq!(h.day(&near, day(29)).unwrap().close, dec(29, 15, 30, 0));
        assert_eq!(h.expires(&near), Some(dec(29, 15, 30, 0)));
        assert_eq!(h.day(&near, day(30)), None);
        let far = nfo("NIFTY26JAN27FUT");
        assert_eq!(h.day(&far, day(29)).unwrap().close, dec(29, 15, 45, 0));
        // Republic Day has no session: it is over at the end of that day.
        assert_eq!(h.expires(&far), Some(at(2027, 1, 27, 0, 0, 0)));
        assert_eq!(h.expires(&infy()), None);
    }

    #[test]
    fn an_evening_session_squares_off_15_minutes_before_its_close() {
        let times = evening().day(&infy(), day(24)).unwrap();
        assert_eq!(times.square_off, dec(24, 19, 0, 0));
    }

    #[test]
    fn orders_are_taken_from_0900_to_the_close() {
        let h = hours();
        for (now, taken) in [
            (dec(24, 8, 59, 59), false),
            (dec(24, 9, 0, 0), true),
            (dec(24, 15, 29, 59), true),
            (dec(24, 15, 30, 0), false),
            (dec(25, 11, 0, 0), false),
        ] {
            assert_eq!(h.takes_orders(&infy(), now), taken, "{now}");
        }
    }

    #[test]
    fn the_paper_day_starts_at_0900() {
        assert_eq!(paper_day(dec(24, 8, 59, 59)), day(23));
        assert_eq!(paper_day(dec(24, 9, 0, 0)), day(24));
        assert_eq!(day_start(day(24)), dec(24, 9, 0, 0));
    }
}
