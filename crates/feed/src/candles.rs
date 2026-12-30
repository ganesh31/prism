//! The candle builder (docs/SPEC.md, Feed bus, candles and replay): 1m
//! candles and today's daily candle from ticks, and N-minute candles from 1m
//! ones, aligned to the session open.

use crate::MarketHours;
use chrono::{DateTime, Duration, DurationRound, NaiveDate, NaiveTime, Utc};
use prism_core::{Candle, InstrumentKey, Tick, ist_date};
use std::collections::HashMap;
use std::sync::Arc;

/// How long after a minute ends its last ticks may still arrive.
pub const GRACE: Duration = Duration::seconds(5);

/// Builds candles for every instrument it is given ticks for.
///
/// A tick's volume is the day's running total, so a minute's volume is how
/// far the total moved. After a break in the feed, the first minute back
/// takes the volume of the break; history corrects it at the next open.
pub struct CandleBuilder {
    hours: Arc<MarketHours>,
    live: HashMap<InstrumentKey, Live>,
}

/// One instrument's day so far.
struct Live {
    date: NaiveDate,
    session: Option<(DateTime<Utc>, DateTime<Utc>)>,
    /// The highest running total seen today.
    total: Option<u64>,
    /// The minute being built.
    minute: Option<Candle>,
    /// The start of the newest minute finished.
    finished: Option<DateTime<Utc>>,
    day: Option<DayTicks>,
}

/// Today's candle as far as ticks tell.
#[derive(Debug, Clone, PartialEq)]
pub struct DayTicks {
    /// Prices since the first tick seen, and the day's whole volume.
    pub candle: Candle,
    /// The time of the newest tick.
    pub at: DateTime<Utc>,
}

impl Live {
    fn new(date: NaiveDate, session: Option<(DateTime<Utc>, DateTime<Utc>)>) -> Self {
        Self {
            date,
            session,
            total: None,
            minute: None,
            finished: None,
            day: None,
        }
    }

    fn finish(&mut self) -> Option<Candle> {
        let done = self.minute.take()?;
        self.finished = Some(done.time);
        Some(done)
    }
}

impl CandleBuilder {
    pub fn new(hours: Arc<MarketHours>) -> Self {
        Self {
            hours,
            live: HashMap::new(),
        }
    }

    /// Adds a tick that arrived at `now`. Returns the minute before, when
    /// this tick is the first of a later one. A tick outside the session, or
    /// for a minute already finished, builds nothing.
    pub fn push(&mut self, tick: &Tick, now: DateTime<Utc>) -> Option<Candle> {
        let date = ist_date(tick.time);
        let minute = to_minute(tick.time);
        let known = self.live.contains_key(&tick.instrument);
        let hours = &self.hours;
        let new_day = || Live::new(date, hours.session_on(&tick.instrument, date));
        let live = self
            .live
            .entry(tick.instrument.clone())
            .or_insert_with(new_day);
        if date < live.date {
            return None;
        }
        let first = !known || date > live.date;
        let mut done = None;
        if date > live.date {
            done = live.finish();
            *live = new_day();
        }
        let (open, close) = live.session?;
        // The first quote of a day repeats the last trade, however old, when
        // the subscription starts late: it says where the volume stands, not
        // what a minute did.
        let old_news = first && minute + Duration::minutes(1) + GRACE <= now;
        if tick.time < open || old_news {
            if old_news {
                // So the same quote sent again builds nothing either.
                live.finished = Some(minute);
            }
            live.total = live.total.max(tick.volume);
            return done;
        }
        let late = live.finished.is_some_and(|f| minute <= f)
            || live.minute.as_ref().is_some_and(|m| minute < m.time);
        if tick.time >= close || late {
            // Its volume stays in the total, so the next tick counts it.
            return done;
        }

        let traded = match (tick.volume, live.total) {
            (Some(now), Some(before)) => now.saturating_sub(before),
            // Nothing to compare with yet.
            _ => 0,
        };
        live.total = live.total.max(tick.volume);
        if live.minute.as_ref().is_some_and(|m| m.time < minute) {
            done = live.finish();
        }
        add(&mut live.minute, tick, minute, traded);
        let day = day_stamp(date);
        let mut candle = live.day.take().map(|d| d.candle);
        add(&mut candle, tick, day, 0);
        live.day = candle.map(|mut candle| {
            candle.volume = live.total.unwrap_or(0);
            DayTicks {
                candle,
                at: tick.time,
            }
        });
        done
    }

    /// Takes every minute that ended at least [`GRACE`] before `now`, so an
    /// instrument that trades rarely, and the last minute of a session, are
    /// finished without another tick.
    pub fn take_finished(&mut self, now: DateTime<Utc>) -> Vec<(InstrumentKey, Candle)> {
        self.live
            .iter_mut()
            .filter_map(|(key, live)| {
                let m = live.minute.as_ref()?;
                (m.time + Duration::minutes(1) + GRACE <= now)
                    .then(|| live.finish())?
                    .map(|c| (key.clone(), c))
            })
            .collect()
    }

    /// The minute being built, as it stands.
    pub fn current(&self, key: &InstrumentKey) -> Option<Candle> {
        self.live.get(key)?.minute.clone()
    }

    /// What ticks say of `date`'s daily candle.
    pub fn day(&self, key: &InstrumentKey, date: NaiveDate) -> Option<DayTicks> {
        let live = self.live.get(key).filter(|l| l.date == date)?;
        live.day.clone()
    }
}

/// Adds a tick to `candle`, or starts one at `time`.
fn add(candle: &mut Option<Candle>, tick: &Tick, time: DateTime<Utc>, volume: u64) {
    let c = candle.get_or_insert(Candle {
        time,
        open: tick.ltp,
        high: tick.ltp,
        low: tick.ltp,
        close: tick.ltp,
        volume: 0,
    });
    c.high = c.high.max(tick.ltp);
    c.low = c.low.min(tick.ltp);
    c.close = tick.ltp;
    c.volume += volume;
}

/// Extends `candle` with the one that follows it.
fn extend(candle: &mut Candle, next: &Candle) {
    candle.high = candle.high.max(next.high);
    candle.low = candle.low.min(next.low);
    candle.close = next.close;
    candle.volume += next.volume;
}

/// `n`-minute candles from 1m ones (oldest first), counted from each day's
/// session open. The last of a session is as short as the session leaves
/// it. On a day the calendar has no session for, they count from the first
/// candle.
///
/// # Panics
///
/// If `n` is zero.
pub fn aggregate(
    minutes: &[Candle],
    n: u32,
    open_on: impl Fn(NaiveDate) -> Option<DateTime<Utc>>,
) -> Vec<Candle> {
    assert!(n > 0, "a candle has at least one minute");
    let mut out: Vec<Candle> = Vec::new();
    let mut day: Option<(NaiveDate, DateTime<Utc>)> = None;
    for m in minutes {
        let date = ist_date(m.time);
        let open = match day {
            Some((d, open)) if d == date => open,
            _ => open_on(date).unwrap_or(m.time),
        };
        day = Some((date, open));
        let into = (m.time - open).num_minutes().rem_euclid(i64::from(n));
        let start = m.time - Duration::minutes(into);
        match out.last_mut().filter(|c| c.time == start) {
            Some(c) => extend(c, m),
            None => out.push(Candle {
                time: start,
                ..m.clone()
            }),
        }
    }
    out
}

/// One candle for a whole day of 1m ones, stamped like history's.
pub fn whole_day(date: NaiveDate, minutes: &[Candle]) -> Option<Candle> {
    let (first, rest) = minutes.split_first()?;
    let mut day = Candle {
        time: day_stamp(date),
        ..first.clone()
    };
    rest.iter().for_each(|m| extend(&mut day, m));
    Some(day)
}

/// A daily candle's time: 00:00 UTC of its IST date.
pub fn day_stamp(date: NaiveDate) -> DateTime<Utc> {
    date.and_time(NaiveTime::MIN).and_utc()
}

/// The start of the minute `t` is in.
pub fn to_minute(t: DateTime<Utc>) -> DateTime<Utc> {
    t.duration_trunc(Duration::minutes(1))
        .expect("a minute fits any time")
}

#[cfg(test)]
mod tests {
    use super::*;
    use prism_calendar::Calendar;
    use prism_core::Exchange;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;

    fn utc(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    fn infy() -> InstrumentKey {
        InstrumentKey::new(Exchange::Nse, "INFY")
    }

    fn hours() -> Arc<MarketHours> {
        Arc::new(MarketHours::new(Calendar::nse()))
    }

    fn tick(time: DateTime<Utc>, ltp: Decimal, volume: u64) -> Tick {
        Tick {
            instrument: infy(),
            ltp,
            volume: Some(volume),
            time,
            previous_close: None,
        }
    }

    /// Pushes ticks as they happen.
    fn push(b: &mut CandleBuilder, at: &str, ltp: Decimal, volume: u64) -> Option<Candle> {
        let at = utc(at);
        b.push(&tick(at, ltp, volume), at)
    }

    fn open_on(date: NaiveDate) -> Option<DateTime<Utc>> {
        hours().session_on(&infy(), date).map(|(open, _)| open)
    }

    /// A session of 1m candles, each different.
    fn session(date: &str) -> Vec<Candle> {
        let (open, close) = hours().session_on(&infy(), date.parse().unwrap()).unwrap();
        (0..(close - open).num_minutes())
            .map(|i| {
                let p = Decimal::from(1000 + (i * 7) % 50);
                Candle {
                    time: open + Duration::minutes(i),
                    open: p,
                    high: p + dec!(3.05),
                    low: p - dec!(2.10),
                    close: p + dec!(1),
                    volume: 10 + u64::try_from(i).unwrap(),
                }
            })
            .collect()
    }

    /// Real quotes around a three-minute break in the feed
    /// (testdata/nuvama/README.md), read as Nuvama's plugin reads them.
    fn recorded() -> Vec<Tick> {
        include_str!("../../../testdata/nuvama/ticks.jsonl")
            .lines()
            .map(|line| {
                let line: serde_json::Value = serde_json::from_str(line).unwrap();
                let field = |name: &str| line["response"]["data"][name].as_str().unwrap();
                let at =
                    chrono::NaiveDateTime::parse_from_str(field("altt"), "%d %b %Y, %I:%M:%S %p");
                Tick {
                    instrument: match field("sym") {
                        "1594_NSE" => infy(),
                        "-29" => InstrumentKey::new(Exchange::NseIndex, "NIFTY"),
                        other => panic!("{other} is not in the recording"),
                    },
                    ltp: field("ltp").parse().unwrap(),
                    volume: Some(field("vol").parse().unwrap()),
                    time: (at.unwrap() - Duration::minutes(330)).and_utc(),
                    previous_close: None,
                }
            })
            .collect()
    }

    /// The expected candles were worked out from the recording apart from
    /// this code; the engine that recorded it stored the same 11:13, 11:16
    /// and 11:17 for INFY.
    #[test]
    fn recorded_ticks_become_candles_across_a_feed_break() {
        let mut b = CandleBuilder::new(hours());
        let mut built = Vec::new();
        for t in recorded() {
            // The engine's timer, then the tick.
            built.extend(b.take_finished(t.time));
            built.extend(b.push(&t, t.time).map(|c| (t.instrument.clone(), c)));
        }
        built.extend(b.take_finished(utc("2026-12-24T05:49:05Z")));
        let of = |key: &InstrumentKey| -> Vec<_> {
            built
                .iter()
                .filter(|(k, _)| k == key)
                .map(|(_, c)| {
                    let at = (c.time + Duration::minutes(330)).format("%H:%M");
                    (at.to_string(), c.open, c.high, c.low, c.close, c.volume)
                })
                .collect()
        };
        // Longer candles from the same recording, counted from 09:15.
        let minutes: Vec<Candle> = built
            .iter()
            .filter(|(k, _)| *k == infy())
            .map(|(_, c)| c.clone())
            .collect();
        let longer = |n| -> Vec<_> {
            aggregate(&minutes, n, |_| Some(utc("2026-12-24T03:45:00Z")))
                .into_iter()
                .map(|c| {
                    let at = (c.time + Duration::minutes(330)).format("%H:%M");
                    (at.to_string(), c.open, c.high, c.low, c.close, c.volume)
                })
                .collect()
        };
        let row = |at: &str, o, h, l, c, v| (at.to_owned(), o, h, l, c, v);
        let (o, l, c) = (dec!(1094.5), dec!(1094.2), dec!(1094.5));
        assert_eq!(longer(75), [row("10:30", o, dec!(1095.7), l, c, 37111)]);
        let three = longer(3);
        assert_eq!(three.len(), 3);
        assert_eq!(
            three[0],
            row("11:12", o, dec!(1095.7), l, dec!(1095.4), 9163)
        );
        let (o, h, l, c) = (dec!(1095.4), dec!(1095.5), dec!(1094.5), dec!(1094.6));
        assert_eq!(three[1], row("11:15", o, h, l, c, 26380));
        assert_eq!((&*three[2].0, three[2].5), ("11:18", 1568));
        assert_eq!(
            of(&infy()),
            [
                row(
                    "11:12",
                    dec!(1094.5),
                    dec!(1094.8),
                    dec!(1094.2),
                    dec!(1094.8),
                    3964
                ),
                row(
                    "11:13",
                    dec!(1094.8),
                    dec!(1095.7),
                    dec!(1094.5),
                    dec!(1095.4),
                    5199
                ),
                // No 11:14 or 11:15; the first minute back has their volume.
                row(
                    "11:16",
                    dec!(1095.4),
                    dec!(1095.5),
                    dec!(1094.9),
                    dec!(1094.9),
                    23035
                ),
                row(
                    "11:17",
                    dec!(1094.9),
                    dec!(1095.0),
                    dec!(1094.5),
                    dec!(1094.6),
                    3345
                ),
                row(
                    "11:18",
                    dec!(1094.6),
                    dec!(1094.8),
                    dec!(1094.4),
                    dec!(1094.5),
                    1568
                ),
            ]
        );
        assert_eq!(
            of(&InstrumentKey::new(Exchange::NseIndex, "NIFTY")),
            [
                row(
                    "11:13",
                    dec!(25338.65),
                    dec!(25341.6),
                    dec!(25337.8),
                    dec!(25340.85),
                    0
                ),
                row(
                    "11:16",
                    dec!(25339.3),
                    dec!(25340.9),
                    dec!(25335),
                    dec!(25336),
                    0
                ),
            ]
        );
        let day = b.day(&infy(), "2026-12-24".parse().unwrap()).unwrap();
        assert_eq!(day.candle.volume, 1_869_445);
    }

    #[test]
    fn a_new_days_first_quote_can_be_old_news_too() {
        let mut b = CandleBuilder::new(hours());
        push(&mut b, "2026-12-22T09:00:00Z", dec!(100), 900);
        // Logged in again at 10:30 the next day; the last trade was at 10:02.
        let now = utc("2026-12-23T05:00:00Z");
        let old = tick(utc("2026-12-23T04:32:10Z"), dec!(105), 50);
        let before = b.push(&old, now).unwrap();
        assert_eq!(before.time, utc("2026-12-22T09:00:00Z"));
        assert_eq!(b.current(&infy()), None);
        assert_eq!(b.day(&infy(), "2026-12-23".parse().unwrap()), None);
        // Sent twice, it still builds nothing.
        assert_eq!(b.push(&old, now), None);
        assert_eq!(b.current(&infy()), None);
        assert_eq!(b.day(&infy(), "2026-12-23".parse().unwrap()), None);
        // It still says what the next trade's volume counts from.
        push(&mut b, "2026-12-23T05:01:00Z", dec!(106), 57);
        let c = b.current(&infy()).unwrap();
        assert_eq!((c.open, c.volume), (dec!(106), 7));
    }

    #[test]
    fn a_session_of_ticks_becomes_its_candles() {
        let minutes = session("2026-12-23");
        assert_eq!(minutes.len(), 375);
        let mut b = CandleBuilder::new(hours());
        let mut built = Vec::new();
        // The pre-open match: volume, but no candle.
        let mut total = 500;
        assert_eq!(push(&mut b, "2026-12-23T03:38:00Z", dec!(1), total), None);
        for m in &minutes {
            for (secs, price) in [(0, m.open), (15, m.low), (30, m.high), (59, m.close)] {
                if secs == 59 {
                    total += m.volume;
                }
                let at = m.time + Duration::seconds(secs);
                built.extend(b.push(&tick(at, price, total), at));
            }
        }
        // The last minute has no tick after it.
        let close = utc("2026-12-23T10:00:00Z");
        assert_eq!(b.take_finished(close), []);
        built.extend(b.take_finished(close + GRACE).into_iter().map(|(_, c)| c));
        assert_eq!(built, minutes);

        let day = b.day(&infy(), "2026-12-23".parse().unwrap()).unwrap();
        let whole = whole_day("2026-12-23".parse().unwrap(), &minutes).unwrap();
        assert_eq!(day.candle.volume, whole.volume + 500);
        assert_eq!(
            Candle {
                volume: whole.volume,
                ..day.candle
            },
            whole
        );
    }

    #[test]
    fn n_minute_candles_count_from_the_open() {
        let minutes = session("2026-12-23");
        let times = |n| -> Vec<String> {
            aggregate(&minutes, n, open_on)
                .iter()
                .map(|c| {
                    let ist = c.time.with_timezone(&prism_core::ist());
                    ist.format("%H:%M").to_string()
                })
                .collect()
        };
        assert_eq!(times(75), ["09:15", "10:30", "11:45", "13:00", "14:15"]);
        assert_eq!(times(3).len(), 125);
        assert_eq!(aggregate(&minutes, 1, open_on), minutes);
        assert_eq!(times(375), ["09:15"]);
        // 60m ends with 15:15 to 15:30.
        let hour = aggregate(&minutes, 60, open_on);
        assert_eq!(times(60).last().unwrap(), "15:15");
        let short: u64 = minutes[360..].iter().map(|m| m.volume).sum();
        assert_eq!(hour.last().unwrap().volume, short);

        let first = &aggregate(&minutes, 3, open_on)[0];
        assert_eq!(
            (first.open, first.close),
            (minutes[0].open, minutes[2].close)
        );
        assert_eq!(
            first.high,
            minutes[..3].iter().map(|m| m.high).max().unwrap()
        );
        assert_eq!(first.low, minutes[..3].iter().map(|m| m.low).min().unwrap());
    }

    #[test]
    fn a_special_session_and_a_missing_minute_keep_the_grid() {
        // Muhurat trading, 14:20 to 15:30, after a normal Friday.
        let mut minutes = session("2026-11-06");
        let mut muhurat = session("2026-11-08");
        // The open itself is missing: the grid does not move.
        muhurat.remove(0);
        minutes.extend(muhurat);
        let bars = aggregate(&minutes, 30, open_on);
        let sunday: Vec<_> = bars.iter().skip(13).map(|c| c.time).collect();
        assert_eq!(
            sunday,
            [
                utc("2026-11-08T08:50:00Z"),
                utc("2026-11-08T09:20:00Z"),
                utc("2026-11-08T09:50:00Z")
            ]
        );
    }

    #[test]
    fn a_new_minute_finishes_the_last_and_late_ticks_do_not_reopen_it() {
        let mut b = CandleBuilder::new(hours());
        push(&mut b, "2026-12-23T05:00:10Z", dec!(100), 1000);
        push(&mut b, "2026-12-23T05:00:50Z", dec!(102), 1010);
        let done = push(&mut b, "2026-12-23T05:01:01Z", dec!(101), 1015).unwrap();
        assert_eq!((done.time, done.volume), (utc("2026-12-23T05:00:00Z"), 10));
        // A late tick: no candle, and its volume goes to the next one.
        assert_eq!(push(&mut b, "2026-12-23T05:00:59Z", dec!(500), 1020), None);
        push(&mut b, "2026-12-23T05:01:02Z", dec!(101), 1022);
        let now = b.current(&infy()).unwrap();
        assert_eq!((now.high, now.volume), (dec!(101), 12));

        // Finished by the clock, not reopened by a tick either.
        assert_eq!(b.take_finished(utc("2026-12-23T05:02:05Z")).len(), 1);
        push(&mut b, "2026-12-23T05:01:59Z", dec!(101), 1022);
        assert_eq!(b.current(&infy()), None);
    }

    #[test]
    fn an_old_quote_on_subscribing_only_sets_the_volume() {
        let mut b = CandleBuilder::new(hours());
        // Last traded 10:20 IST, received 10:30.
        let old = tick(utc("2026-12-23T04:50:00Z"), dec!(90), 700);
        b.push(&old, utc("2026-12-23T05:00:00Z"));
        assert_eq!(b.current(&infy()), None);
        push(&mut b, "2026-12-23T05:00:10Z", dec!(100), 705);
        assert_eq!(b.current(&infy()).unwrap().volume, 5);
    }

    #[test]
    fn nothing_is_built_outside_a_session() {
        let mut b = CandleBuilder::new(hours());
        for at in [
            "2026-12-23T03:44:59Z", // 09:14:59
            "2026-12-23T10:00:00Z", // 15:30:00
            "2026-12-25T05:00:00Z", // Christmas
        ] {
            push(&mut b, at, dec!(100), 10);
            assert_eq!(b.current(&infy()), None, "{at}");
        }
    }

    #[test]
    fn a_new_day_starts_afresh() {
        let mut b = CandleBuilder::new(hours());
        push(&mut b, "2026-12-23T09:59:50Z", dec!(100), 9000);
        let done = push(&mut b, "2026-12-24T03:45:01Z", dec!(110), 40).unwrap();
        assert_eq!(done.time, utc("2026-12-23T09:59:00Z"));
        push(&mut b, "2026-12-24T03:45:02Z", dec!(111), 45);
        let now = b.current(&infy()).unwrap();
        assert_eq!((now.open, now.volume), (dec!(110), 5));
        assert_eq!(b.day(&infy(), "2026-12-23".parse().unwrap()), None);
    }

    #[test]
    fn an_index_has_no_volume() {
        let mut b = CandleBuilder::new(hours());
        let at = utc("2026-12-23T05:00:00Z");
        let nifty = InstrumentKey::new(Exchange::NseIndex, "NIFTY");
        let t = Tick {
            instrument: nifty.clone(),
            volume: None,
            ..tick(at, dec!(25000.05), 0)
        };
        b.push(&t, at);
        assert_eq!(b.current(&nifty).unwrap().volume, 0);
    }
}
