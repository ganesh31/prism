//! The NSE market calendar (docs/SPEC.md, Feed bus, candles and replay:
//! Market calendar).
//!
//! Answers whether an IST date is a trading day for a segment and, if so,
//! its session open and close. The data is `calendar/nse.toml`, built into
//! the binary: dated normal session times, weekday holidays, and special
//! sessions (Muhurat, Budget day). The idea of a holiday table with special sessions
//! follows OpenAlgo's database/market_calendar_db.py (AGPL-3.0, commit
//! 701f303), whose 2026 data the file is seeded from.
//!
//! A date in a year the file does not cover is [`Day::Unknown`], never a
//! guess. Callers that must go on treat it with [`Calendar::day_or_regular`],
//! which assumes a normal weekday and says so.

use chrono::{DateTime, Datelike, FixedOffset, NaiveDate, NaiveTime, Utc, Weekday};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// The calendar file, built in.
pub const NSE_TOML: &str = include_str!("../../../calendar/nse.toml");

/// Which part of NSE a session belongs to. `Cash` covers NSE equity and
/// its indices; `Fno` covers equity derivatives (NFO), which close later
/// than cash since 7 December 2026.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Segment {
    Cash,
    Fno,
}

/// One day's continuous trading session, in IST.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Session {
    pub open: NaiveTime,
    pub close: NaiveTime,
}

impl Session {
    /// Minutes from open to close (375 for 09:15 to 15:30).
    pub fn minutes(&self) -> i64 {
        (self.close - self.open).num_minutes()
    }

    /// Whether `time` (IST) is within the session: from the open, up to but
    /// not including the close.
    pub fn contains(&self, time: NaiveTime) -> bool {
        self.open <= time && time < self.close
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Day {
    /// A trading day with this session. `special` names a special session
    /// (Muhurat, Budget day), `None` on a normal day.
    Open {
        session: Session,
        special: Option<String>,
    },
    /// No trading: a weekend, or the named holiday.
    Closed { holiday: Option<String> },
    /// The file has no data for this year.
    Unknown,
}

#[derive(Debug, thiserror::Error)]
pub enum CalendarError {
    #[error("calendar file is invalid: {0}")]
    Parse(String),
}

#[derive(Deserialize)]
struct File {
    years: Vec<i32>,
    regular: Vec<Regular>,
    #[serde(default)]
    holiday: Vec<Holiday>,
    #[serde(default)]
    special: Vec<Special>,
}

#[derive(Deserialize)]
struct Regular {
    from: toml::value::Datetime,
    cash: [String; 2],
    fno: [String; 2],
}

#[derive(Deserialize)]
struct Holiday {
    date: toml::value::Datetime,
    name: String,
    source: String,
}

#[derive(Deserialize)]
struct Special {
    date: toml::value::Datetime,
    name: String,
    cash: [String; 2],
    fno: [String; 2],
    source: String,
}

#[derive(Debug, Clone, Copy)]
struct Times {
    cash: Session,
    fno: Session,
}

impl Times {
    fn of(&self, segment: Segment) -> Session {
        match segment {
            Segment::Cash => self.cash,
            Segment::Fno => self.fno,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Calendar {
    years: BTreeSet<i32>,
    /// Normal session times, each from its date on.
    regular: BTreeMap<NaiveDate, Times>,
    holidays: HashMap<NaiveDate, String>,
    special: HashMap<NaiveDate, (String, Times)>,
}

fn date(d: &toml::value::Datetime) -> Result<NaiveDate, CalendarError> {
    let bad = || CalendarError::Parse(format!("{d} is not a plain date"));
    match (d.date, d.time) {
        (Some(x), None) => {
            NaiveDate::from_ymd_opt(x.year.into(), x.month.into(), x.day.into()).ok_or_else(bad)
        }
        _ => Err(bad()),
    }
}

fn session(pair: &[String; 2]) -> Result<Session, CalendarError> {
    let t = |s: &str| {
        NaiveTime::parse_from_str(s, "%H:%M")
            .map_err(|e| CalendarError::Parse(format!("time {s:?}: {e}")))
    };
    let s = Session {
        open: t(&pair[0])?,
        close: t(&pair[1])?,
    };
    if s.open >= s.close {
        return Err(CalendarError::Parse(format!(
            "session {} to {} closes before it opens",
            pair[0], pair[1]
        )));
    }
    Ok(s)
}

fn times(cash: &[String; 2], fno: &[String; 2]) -> Result<Times, CalendarError> {
    Ok(Times {
        cash: session(cash)?,
        fno: session(fno)?,
    })
}

fn ist() -> FixedOffset {
    FixedOffset::east_opt(5 * 3600 + 30 * 60).expect("+05:30 is a valid offset")
}

impl Calendar {
    /// The built-in NSE calendar.
    pub fn nse() -> Self {
        Self::parse(NSE_TOML).expect("calendar/nse.toml is checked by the tests")
    }

    pub fn parse(text: &str) -> Result<Self, CalendarError> {
        let f: File = toml::from_str(text).map_err(|e| CalendarError::Parse(e.to_string()))?;
        let mut cal = Calendar {
            years: f.years.into_iter().collect(),
            regular: BTreeMap::new(),
            holidays: HashMap::new(),
            special: HashMap::new(),
        };
        for r in &f.regular {
            let from = date(&r.from)?;
            if cal.regular.insert(from, times(&r.cash, &r.fno)?).is_some() {
                return Err(CalendarError::Parse(format!(
                    "regular times from {from} are listed twice"
                )));
            }
        }
        let Some(first) = cal.regular.keys().next() else {
            return Err(CalendarError::Parse("no regular session times".into()));
        };
        // Every weekday of a covered year needs times in force, never a
        // later entry's.
        let Some(year) = cal.years.first() else {
            return Err(CalendarError::Parse("`years` is empty".into()));
        };
        if NaiveDate::from_ymd_opt(*year, 1, 1).is_none_or(|start| *first > start) {
            return Err(CalendarError::Parse(format!(
                "regular times start on {first}, after {year} begins"
            )));
        }
        for h in &f.holiday {
            let d = date(&h.date)?;
            if h.source.trim().is_empty() {
                return Err(CalendarError::Parse(format!("holiday {d} has no source")));
            }
            if cal.holidays.insert(d, h.name.clone()).is_some() {
                return Err(CalendarError::Parse(format!("holiday {d} is listed twice")));
            }
        }
        for s in &f.special {
            let d = date(&s.date)?;
            if s.source.trim().is_empty() {
                return Err(CalendarError::Parse(format!(
                    "special session {d} has no source"
                )));
            }
            if cal.holidays.contains_key(&d) {
                return Err(CalendarError::Parse(format!(
                    "{d} is both a holiday and a special session"
                )));
            }
            if cal
                .special
                .insert(d, (s.name.clone(), times(&s.cash, &s.fno)?))
                .is_some()
            {
                return Err(CalendarError::Parse(format!(
                    "special session {d} is listed twice"
                )));
            }
        }
        for d in cal.holidays.keys().chain(cal.special.keys()) {
            if !cal.years.contains(&d.year()) {
                return Err(CalendarError::Parse(format!(
                    "{d} is in a year not listed under `years`"
                )));
            }
        }
        Ok(cal)
    }

    /// The years the file covers.
    pub fn years(&self) -> impl Iterator<Item = i32> + '_ {
        self.years.iter().copied()
    }

    /// The normal session times in force on `date`, or the latest known
    /// ones when its year is not covered.
    fn regular_on(&self, date: NaiveDate) -> Times {
        let last = if self.years.contains(&date.year()) {
            self.regular.range(..=date).next_back()
        } else {
            self.regular.last_key_value()
        };
        last.map(|(_, t)| *t)
            .expect("parse refuses a file without times for its years")
    }

    /// What `date` (IST) is for `segment`.
    pub fn day(&self, date: NaiveDate, segment: Segment) -> Day {
        if !self.years.contains(&date.year()) {
            return Day::Unknown;
        }
        if let Some((name, t)) = self.special.get(&date) {
            return Day::Open {
                session: t.of(segment),
                special: Some(name.clone()),
            };
        }
        if let Some(name) = self.holidays.get(&date) {
            return Day::Closed {
                holiday: Some(name.clone()),
            };
        }
        self.weekday(date, segment)
    }

    fn weekday(&self, date: NaiveDate, segment: Segment) -> Day {
        match date.weekday() {
            Weekday::Sat | Weekday::Sun => Day::Closed { holiday: None },
            _ => Day::Open {
                session: self.regular_on(date).of(segment),
                special: None,
            },
        }
    }

    /// Like [`Calendar::day`], but a year the file does not cover is taken
    /// as normal weekdays with the latest known times; the `bool` is `true`
    /// when that was assumed, so the caller can warn that holidays are
    /// unknown.
    pub fn day_or_regular(&self, date: NaiveDate, segment: Segment) -> (Day, bool) {
        match self.day(date, segment) {
            Day::Unknown => (self.weekday(date, segment), true),
            known => (known, false),
        }
    }

    /// Whether `segment` is trading at `now`; `None` when the year is not
    /// covered.
    pub fn is_open(&self, now: DateTime<Utc>, segment: Segment) -> Option<bool> {
        let local = now.with_timezone(&ist());
        match self.day(local.date_naive(), segment) {
            Day::Unknown => None,
            Day::Closed { .. } => Some(false),
            Day::Open { session, .. } => Some(session.contains(local.time())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn hm(h: u32, m: u32) -> NaiveTime {
        NaiveTime::from_hms_opt(h, m, 0).unwrap()
    }

    fn open(day: Day) -> Session {
        match day {
            Day::Open { session, .. } => session,
            other => panic!("expected open, got {other:?}"),
        }
    }

    #[test]
    fn the_built_in_file_parses() {
        let cal = Calendar::nse();
        assert_eq!(cal.years().collect::<Vec<_>>(), [2026, 2027]);
    }

    #[test]
    fn the_holiday_lists_match_the_circulars() {
        let cal = Calendar::nse();
        let count = |year| cal.holidays.keys().filter(|d| d.year() == year).count();
        // 15 in NSE/FAOP/71777, plus 15 January from NSE/FAOP/72262.
        assert_eq!(count(2026), 16);
        // 10 in NSE/CMTR/78111 and NSE/FAOP/78112.
        assert_eq!(count(2027), 10);
        // All on weekdays: weekend holidays are not listed.
        for d in cal.holidays.keys() {
            assert!(!matches!(d.weekday(), Weekday::Sat | Weekday::Sun), "{d}");
        }
    }

    #[test]
    fn a_2026_holiday_is_closed() {
        let cal = Calendar::nse();
        for seg in [Segment::Cash, Segment::Fno] {
            assert_eq!(
                cal.day(d(2026, 12, 25), seg),
                Day::Closed {
                    holiday: Some("Christmas".into())
                }
            );
        }
        // Added after the first circular, by NSE/FAOP/72262.
        assert!(matches!(
            cal.day(d(2026, 1, 15), Segment::Cash),
            Day::Closed { .. }
        ));
    }

    #[test]
    fn a_2027_holiday_is_closed_and_other_weekdays_trade() {
        let cal = Calendar::nse();
        // Muhurat day too, until NSE announces its session times.
        for date in [d(2027, 3, 22), d(2027, 6, 16), d(2027, 10, 29)] {
            for seg in [Segment::Cash, Segment::Fno] {
                assert!(matches!(
                    cal.day(date, seg),
                    Day::Closed { holiday: Some(_) }
                ));
            }
        }
        let close = |seg| open(cal.day(d(2027, 1, 1), seg)).close;
        assert_eq!(close(Segment::Cash), hm(15, 30));
        assert_eq!(close(Segment::Fno), hm(15, 45));
    }

    #[test]
    fn muhurat_has_its_own_times_on_a_sunday() {
        let cal = Calendar::nse();
        let day = cal.day(d(2026, 11, 8), Segment::Cash);
        assert!(matches!(&day, Day::Open { special: Some(n), .. } if n.contains("Muhurat")));
        assert_eq!(
            open(day),
            Session {
                open: hm(14, 20),
                close: hm(15, 30)
            }
        );
        assert_eq!(
            open(cal.day(d(2026, 11, 8), Segment::Fno)).close,
            hm(15, 40)
        );
    }

    #[test]
    fn budget_day_trades_on_a_sunday() {
        let cal = Calendar::nse();
        for seg in [Segment::Cash, Segment::Fno] {
            let day = cal.day(d(2026, 2, 1), seg);
            assert!(matches!(&day, Day::Open { special: Some(n), .. } if n.contains("Budget")));
            let s = open(day);
            assert_eq!((s.open, s.close), (hm(9, 15), hm(15, 30)));
        }
    }

    #[test]
    fn a_normal_weekday_and_a_weekend() {
        let cal = Calendar::nse();
        // Monday 21 December 2026.
        let cash = open(cal.day(d(2026, 12, 21), Segment::Cash));
        assert_eq!(
            (cash.open, cash.close, cash.minutes()),
            (hm(9, 15), hm(15, 30), 375)
        );
        let fno = open(cal.day(d(2026, 12, 21), Segment::Fno));
        assert_eq!(
            (fno.open, fno.close, fno.minutes()),
            (hm(9, 15), hm(15, 45), 390)
        );
        assert_eq!(
            cal.day(d(2026, 12, 19), Segment::Cash),
            Day::Closed { holiday: None }
        );
    }

    #[test]
    fn fno_close_follows_its_dated_changes() {
        let cal = Calendar::nse();
        let close = |date| open(cal.day(date, Segment::Fno)).close;
        assert_eq!(close(d(2026, 7, 31)), hm(15, 30));
        assert_eq!(close(d(2026, 8, 3)), hm(15, 40));
        assert_eq!(close(d(2026, 12, 4)), hm(15, 40));
        assert_eq!(close(d(2026, 12, 7)), hm(15, 45));
        // Cash never moved.
        assert_eq!(
            open(cal.day(d(2026, 8, 3), Segment::Cash)).close,
            hm(15, 30)
        );
    }

    #[test]
    fn a_year_outside_the_file_is_unknown_not_guessed() {
        let cal = Calendar::nse();
        assert_eq!(cal.day(d(2028, 1, 3), Segment::Cash), Day::Unknown);
        assert_eq!(cal.day(d(2025, 12, 31), Segment::Fno), Day::Unknown);
        // Callers that must go on get a normal weekday, flagged as assumed.
        let (day, assumed) = cal.day_or_regular(d(2028, 1, 3), Segment::Fno);
        assert!(assumed);
        assert_eq!(open(day).close, hm(15, 45));
        // The latest times, for a year before the file's first entry too.
        let (day, assumed) = cal.day_or_regular(d(2025, 12, 31), Segment::Fno);
        assert!(assumed);
        assert_eq!(open(day).close, hm(15, 45));
        let (day, assumed) = cal.day_or_regular(d(2028, 1, 1), Segment::Cash);
        assert!(assumed);
        assert_eq!(day, Day::Closed { holiday: None });
        assert!(!cal.day_or_regular(d(2026, 12, 21), Segment::Cash).1);
    }

    #[test]
    fn is_open_reads_ist() {
        let cal = Calendar::nse();
        let utc = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc);
        // 09:15 IST is 03:45 UTC; 15:30 IST is 10:00 UTC.
        assert_eq!(
            cal.is_open(utc("2026-12-21T03:44:59Z"), Segment::Cash),
            Some(false)
        );
        assert_eq!(
            cal.is_open(utc("2026-12-21T03:45:00Z"), Segment::Cash),
            Some(true)
        );
        assert_eq!(
            cal.is_open(utc("2026-12-21T10:00:00Z"), Segment::Cash),
            Some(false)
        );
        assert_eq!(
            cal.is_open(utc("2026-12-21T10:10:00Z"), Segment::Fno),
            Some(true)
        );
        assert_eq!(
            cal.is_open(utc("2026-12-25T05:00:00Z"), Segment::Cash),
            Some(false)
        );
        assert_eq!(
            cal.is_open(utc("2028-01-03T05:00:00Z"), Segment::Cash),
            None
        );
    }

    #[test]
    fn a_bad_file_is_refused() {
        let base = "years = [2026]\n[[regular]]\nfrom = 2026-01-01\ncash = [\"09:15\", \"15:30\"]\nfno = [\"09:15\", \"15:45\"]\n";
        assert!(Calendar::parse(base).is_ok());
        let no_source = format!(
            "{base}[[holiday]]\ndate = 2026-01-26\nname = \"Republic Day\"\nsource = \"\"\n"
        );
        assert!(Calendar::parse(&no_source).is_err());
        let other_year = format!(
            "{base}[[holiday]]\ndate = 2027-01-26\nname = \"Republic Day\"\nsource = \"x\"\n"
        );
        assert!(Calendar::parse(&other_year).is_err());
        let backwards = base.replace("\"15:30\"", "\"09:00\"");
        assert!(Calendar::parse(&backwards).is_err());
        let refused = |text: &str, why: &str| {
            let e = Calendar::parse(text).unwrap_err().to_string();
            assert!(e.contains(why), "{e}");
        };
        refused(&base.replace("[2026]", "[]"), "`years` is empty");
        // 5 January would otherwise take March's times.
        refused(
            &base.replace("2026-01-01", "2026-03-01"),
            "after 2026 begins",
        );
        let regular = base.split_once('\n').unwrap().1;
        refused(&format!("{base}{regular}"), "listed twice");
        let special = "[[special]]\ndate = 2026-02-01\nname = \"Budget\"\ncash = [\"09:15\", \"15:30\"]\nfno = [\"09:15\", \"15:30\"]\nsource = \"x\"\n";
        assert!(Calendar::parse(&format!("{base}{special}")).is_ok());
        refused(&format!("{base}{special}{special}"), "listed twice");
    }
}
