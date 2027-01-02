//! Candles of any number of minutes, built from smaller ones (docs/SPEC.md,
//! Feed bus and candles).

use chrono::{DateTime, Duration, NaiveDate, Utc};
use prism_core::{Candle, ist_date};

/// Extends `candle` with the one that follows it.
fn extend(candle: &mut Candle, next: &Candle) {
    candle.high = candle.high.max(next.high);
    candle.low = candle.low.min(next.low);
    candle.close = next.close;
    candle.volume += next.volume;
}

/// `n`-minute candles from ones of a size that divides `n` (oldest first),
/// counted from each day's session open. The last of a session is as short
/// as the session leaves it. On a day the calendar has no session for, they
/// count from the first candle.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MarketHours;
    use prism_calendar::Calendar;
    use prism_core::{Exchange, InstrumentKey};
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;

    fn utc(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    fn infy() -> InstrumentKey {
        InstrumentKey::new(Exchange::Nse, "INFY")
    }

    fn hours() -> MarketHours {
        MarketHours::new(Calendar::nse())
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
}
