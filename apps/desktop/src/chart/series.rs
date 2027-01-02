//! The candles of one symbol and interval: pages of history and live ticks
//! go in, candles to draw come out (docs/SPEC.md, Feed bus and candles).

use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use prism_core::{Candle, InstrumentKey, Tick, ist_date};
use prism_feed::MarketHours;

/// The size of a chart's candles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Interval {
    Minutes(u32),
    Day,
}

impl Interval {
    /// The buttons.
    pub const CHOICES: [Self; 5] = [
        Self::Minutes(1),
        Self::Minutes(5),
        Self::Minutes(15),
        Self::Minutes(60),
        Self::Day,
    ];

    /// What was typed as minutes, if it is from 1 to `most` of them.
    pub fn typed(text: &str, most: u32) -> Option<Self> {
        let text = text.trim();
        let digits = text.strip_suffix('m').unwrap_or(text).trim_end();
        // A number may also be read from "+5".
        let minutes = digits.parse().ok().filter(|_| !digits.starts_with('+'))?;
        (1..=most)
            .contains(&minutes)
            .then_some(Self::Minutes(minutes))
    }

    /// As a button says it.
    pub fn title(self) -> String {
        match self {
            Self::Day => "1D".into(),
            minutes => minutes.to_string(),
        }
    }
}

impl Default for Interval {
    fn default() -> Self {
        Self::Minutes(5)
    }
}

/// The name the engine takes, and a saved layout holds.
impl fmt::Display for Interval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Day => f.write_str("D"),
            Self::Minutes(60) => f.write_str("1h"),
            Self::Minutes(n) => write!(f, "{n}m"),
        }
    }
}

impl FromStr for Interval {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, ()> {
        match s {
            "D" => return Ok(Self::Day),
            "1h" => return Ok(Self::Minutes(60)),
            _ => {}
        }
        let minutes = s.strip_suffix('m').and_then(|n| n.parse().ok());
        minutes.filter(|n| *n > 0).map(Self::Minutes).ok_or(())
    }
}

/// How a newest page went in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Joined {
    /// With the candles already there, if any.
    Kept,
    /// It starts after the last of them, so they were dropped: candles may
    /// be missing in between.
    Restarted,
}

pub struct Series {
    key: InstrumentKey,
    interval: Interval,
    hours: Arc<MarketHours>,
    /// Oldest first, one per start.
    bars: Vec<Candle>,
    /// Up to this candle none is missing, as far as the broker knows; what
    /// comes after it is from ticks.
    known: Option<DateTime<Utc>>,
    /// When the newest page was asked for. The candles that had ended by then
    /// are final.
    paged: Option<DateTime<Utc>>,
    /// The time of the newest tick.
    ticked: Option<DateTime<Utc>>,
    /// Ticks were missed since the newest one, so a page knows a later price.
    missed: bool,
    /// The day's volume so far, as a tick of that day said it last.
    volume: Option<(NaiveDate, u64)>,
}

impl Series {
    pub fn new(key: InstrumentKey, interval: Interval, hours: Arc<MarketHours>) -> Self {
        Self {
            key,
            interval,
            hours,
            bars: Vec::new(),
            known: None,
            paged: None,
            ticked: None,
            missed: false,
            volume: None,
        }
    }

    /// Oldest first.
    pub fn bars(&self) -> &[Candle] {
        &self.bars
    }

    /// The start and the end of the candle at a time; `None` outside a
    /// session.
    fn around(&self, at: DateTime<Utc>) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        match self.interval {
            Interval::Minutes(n) => self.hours.bar(&self.key, n, at),
            Interval::Day => {
                let date = ist_date(at);
                let (open, close) = self.hours.session_on(&self.key, date)?;
                let start = date.and_time(NaiveTime::MIN).and_utc();
                (open <= at && at < close).then_some((start, close))
            }
        }
    }

    /// When the first candle ends that had not ended at a time; `None` for an
    /// exchange whose hours are not known.
    pub fn next_end(&self, at: DateTime<Utc>) -> Option<DateTime<Utc>> {
        // No exchange is closed for a month.
        let mut days = ist_date(at).iter_days().take(31);
        days.find_map(|day| {
            let (open, close) = self.hours.session_on(&self.key, day)?;
            let (_, end) = self.around(at.max(open)).filter(|_| at < close)?;
            Some(end)
        })
    }

    /// Ticks were missed: what was traded meanwhile is not for the next one's
    /// candle alone.
    pub fn lost(&mut self) {
        self.volume = None;
        self.missed = true;
    }

    /// Takes the newest page, asked for at this time. Its finished candles replace ours. Of the one
    /// still forming, both count: the page knows its start, and the ticks
    /// the latest prices, if there are any. A candle the page lacks stays.
    pub fn newest(&mut self, page: Vec<Candle>, asked: DateTime<Utc>) -> Joined {
        let (Some(first), Some(last)) = (page.first(), page.last()) else {
            return Joined::Kept;
        };
        let (first, last) = (first.time, last.time);
        let gap = self.known.is_some_and(|known| known < first);
        if gap {
            self.bars.retain(|ours| ours.time >= first);
        }
        self.known = Some(last);
        self.paged = Some(asked);
        let forming = self.around(asked).map(|(start, _)| start);
        for theirs in page {
            let (start, mut more) = (theirs.time, theirs.volume);
            match self.bars.binary_search_by_key(&theirs.time, |c| c.time) {
                Ok(i) if forming == Some(theirs.time) => {
                    let ours = &mut self.bars[i];
                    ours.open = theirs.open;
                    ours.high = ours.high.max(theirs.high);
                    ours.low = ours.low.min(theirs.low);
                    more = more.saturating_sub(ours.volume);
                    ours.volume += more;
                    if self.missed || self.ticked.is_none_or(|last| last < theirs.time) {
                        ours.close = theirs.close;
                    }
                }
                Ok(i) => self.bars[i] = theirs,
                Err(i) => self.bars.insert(i, theirs),
            }
            // What the page added, the next tick must not add again.
            if forming == Some(start)
                && let Some((_, before)) = &mut self.volume
            {
                *before += more;
            }
        }
        match gap {
            true => Joined::Restarted,
            false => Joined::Kept,
        }
    }

    /// Puts the page before the first candle in front.
    pub fn older(&mut self, mut page: Vec<Candle>) {
        if let Some(first) = self.bars.first() {
            page.retain(|c| c.time < first.time);
        }
        page.append(&mut self.bars);
        self.bars = page;
    }

    /// Moves the last candle, or starts the next one. A tick from outside a
    /// session, or older than what is here, changes nothing.
    pub fn tick(&mut self, tick: &Tick) {
        let Some((start, end)) = self.around(tick.time) else {
            return;
        };
        let old = self.paged.is_some_and(|asked| end <= asked)
            || self.ticked.is_some_and(|last| tick.time < last)
            || self.bars.last().is_some_and(|last| start < last.time);
        if old || tick.instrument != self.key {
            return;
        }
        let last = self.ticked.replace(tick.time);
        // After a long silence, what was traded is not this candle's alone.
        let silent = last.is_some_and(|last| start - last > end - start);
        if silent {
            self.lost();
        }
        // The last one sent again is not news.
        if last.is_none_or(|last| last < tick.time) {
            self.missed = false;
        }
        let date = ist_date(tick.time);
        // By how much the day's volume grew since the last tick.
        let grown = tick.volume.map_or(0, |now| {
            let before = self.volume.replace((date, now));
            let before = before.filter(|(day, _)| *day == date);
            before.map_or(0, |(_, before)| now.saturating_sub(before))
        });
        let price = tick.ltp;
        if self.bars.last().is_none_or(|last| last.time < start) {
            self.bars.push(Candle {
                time: start,
                open: price,
                high: price,
                low: price,
                close: price,
                volume: 0,
            });
        }
        let last = self.bars.last_mut().expect("one was just there");
        last.high = last.high.max(price);
        last.low = last.low.min(price);
        last.close = price;
        match self.interval {
            Interval::Minutes(_) => last.volume += grown,
            Interval::Day => last.volume = tick.volume.unwrap_or(last.volume),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prism_calendar::Calendar;
    use prism_core::Exchange;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;

    /// An IST time on Monday 28 December 2026, or `29 09:15` the day after.
    fn at(time: &str) -> DateTime<Utc> {
        let (day, time) = time.split_once(' ').unwrap_or(("28", time));
        let seconds = if time.len() == 5 { ":00" } else { "" };
        format!("2026-12-{day}T{time}{seconds}+05:30")
            .parse()
            .unwrap()
    }

    fn infy() -> InstrumentKey {
        InstrumentKey::new(Exchange::Nse, "INFY")
    }

    fn series(interval: Interval) -> Series {
        let hours = Arc::new(MarketHours::new(Calendar::nse()));
        Series::new(infy(), interval, hours)
    }

    fn minutes(n: u32) -> Series {
        series(Interval::Minutes(n))
    }

    /// O, H, L, C and V.
    type Values = (Decimal, Decimal, Decimal, Decimal, u64);

    fn bar(time: DateTime<Utc>, (open, high, low, close, volume): Values) -> Candle {
        Candle {
            time,
            open,
            high,
            low,
            close,
            volume,
        }
    }

    /// One without movement, which stands for itself.
    fn flat(time: &str, price: Decimal) -> Candle {
        bar(at(time), (price, price, price, price, 10))
    }

    fn values(c: &Candle) -> Values {
        (c.open, c.high, c.low, c.close, c.volume)
    }

    fn tick(time: &str, ltp: Decimal, volume: Option<u64>) -> Tick {
        Tick {
            instrument: infy(),
            ltp,
            volume,
            time: at(time),
            previous_close: None,
        }
    }

    fn starts(s: &Series) -> Vec<DateTime<Utc>> {
        s.bars().iter().map(|c| c.time).collect()
    }

    #[test]
    fn typed_minutes_go_up_to_a_session() {
        let typed = |text| Interval::typed(text, 375);
        for (text, minutes) in [
            ("1", 1),
            ("75", 75),
            (" 75 m ", 75),
            ("60m", 60),
            ("375", 375),
        ] {
            assert_eq!(typed(text), Some(Interval::Minutes(minutes)), "{text}");
        }
        for text in [
            "",
            "m",
            "0",
            "376",
            "-5",
            "+5",
            "2.5",
            "1h",
            "D",
            "99999999999",
        ] {
            assert_eq!(typed(text), None, "{text}");
        }
    }

    #[test]
    fn an_interval_has_one_saved_name() {
        let names = ["1m", "5m", "15m", "1h", "D"];
        for (interval, name) in Interval::CHOICES.into_iter().zip(names) {
            assert_eq!(interval.to_string(), name);
            assert_eq!(name.parse(), Ok(interval));
        }
        assert_eq!("75m".parse(), Ok(Interval::Minutes(75)));
        for bad in ["", "m", "5", "0m", "-5m", "d"] {
            assert_eq!(bad.parse::<Interval>(), Err(()), "{bad}");
        }
        assert_eq!(Interval::Day.title(), "1D");
        assert_eq!(Interval::Minutes(120).title(), "120m");
        assert_eq!(Interval::Minutes(60).title(), "1h");
    }

    #[test]
    fn a_tick_moves_the_last_candle() {
        let mut s = minutes(1);
        let first = (dec!(100), dec!(101), dec!(99), dec!(100), 10);
        s.newest(vec![bar(at("09:15"), first)], at("09:15:30"));
        // Its volume is the day's so far: the first only says where it stands.
        s.tick(&tick("09:15:40", dec!(102), Some(50)));
        s.tick(&tick("09:15:41", dec!(98), Some(57)));
        // Without one, only the price counts.
        s.tick(&tick("09:15:42", dec!(98.5), None));
        s.tick(&tick("09:15:43", dec!(98.5), Some(60)));
        let moved = (dec!(100), dec!(102), dec!(98), dec!(98.5), 20);
        assert_eq!(s.bars().iter().map(values).collect::<Vec<_>>(), [moved]);
    }

    #[test]
    fn a_later_tick_starts_the_next_candle() {
        let mut s = minutes(60);
        s.newest(vec![flat("09:15", dec!(100))], at("10:14"));
        s.tick(&tick("10:14:59", dec!(101), Some(50)));
        s.tick(&tick("10:15:00", dec!(103), Some(54)));
        assert_eq!(starts(&s), [at("09:15"), at("10:15")]);
        let next = (dec!(103), dec!(103), dec!(103), dec!(103), 4);
        assert_eq!(values(&s.bars()[1]), next);
        // The running volume starts again each day.
        s.tick(&tick("29 09:15:01", dec!(104), Some(9)));
        assert_eq!(s.bars()[2].volume, 0);
    }

    #[test]
    fn old_and_repeated_quotes_change_nothing() {
        let mut s = minutes(5);
        s.newest(
            vec![flat("15:20", dec!(100)), flat("15:25", dec!(100))],
            at("15:29"),
        );
        s.tick(&tick("15:29:30", dec!(101), Some(50)));
        let before = s.bars().to_vec();
        for time in [
            "09:14:59", "15:20:10", "15:29:29", "15:30:00", "18:00", "27 12:00",
        ] {
            s.tick(&tick(time, dec!(500), Some(99)));
        }
        assert_eq!(s.bars(), before);
    }

    #[test]
    fn a_late_quote_does_not_change_a_finished_candle() {
        let mut s = minutes(5);
        s.newest(vec![flat("15:25", dec!(100))], at("18:00"));
        let before = s.bars().to_vec();
        s.tick(&tick("15:29:58", dec!(97), Some(50)));
        assert_eq!(s.bars(), before);
        // One that was still forming then goes on.
        let mut s = minutes(5);
        s.newest(vec![flat("10:00", dec!(100))], at("10:02"));
        s.tick(&tick("10:01:59", dec!(97), Some(50)));
        assert_eq!(s.bars()[0].close, dec!(97));
    }

    #[test]
    fn volume_missed_for_long_is_not_one_candles() {
        let mut s = minutes(5);
        s.tick(&tick("10:04:50", dec!(100), Some(100)));
        s.tick(&tick("10:05:10", dec!(100), Some(103)));
        assert_eq!(s.bars()[1].volume, 3);
        s.tick(&tick("11:00:10", dec!(100), Some(9000)));
        s.tick(&tick("11:00:20", dec!(100), Some(9004)));
        assert_eq!(s.bars()[2].volume, 4);
    }

    #[test]
    fn without_ticks_the_forming_candle_closes_as_the_page_says() {
        let mut s = series(Interval::Day);
        let day = at("28 05:30");
        let page = |close| vec![bar(day, (dec!(100), dec!(112), dec!(99), close, 5))];
        s.newest(page(dec!(100)), at("10:00"));
        s.newest(page(dec!(110)), at("11:00"));
        assert_eq!(s.bars()[0].close, dec!(110));
        s.tick(&tick("11:00:10", dec!(105), None));
        s.newest(page(dec!(110)), at("11:01"));
        assert_eq!(s.bars()[0].close, dec!(105));
    }

    #[test]
    fn a_price_from_before_a_loss_gives_way_to_the_page() {
        let mut s = series(Interval::Day);
        let day = at("28 05:30");
        let page = || vec![bar(day, (dec!(100), dec!(112), dec!(99), dec!(110), 5))];
        s.tick(&tick("10:00:00", dec!(100), None));
        s.lost();
        // The last price from before, sent again.
        s.tick(&tick("10:00:00", dec!(100), None));
        s.newest(page(), at("11:00"));
        assert_eq!(s.bars()[0].close, dec!(110));
        // A new one counts again.
        s.tick(&tick("11:00:10", dec!(105), None));
        s.newest(page(), at("11:01"));
        assert_eq!(s.bars()[0].close, dec!(105));
    }

    #[test]
    fn volume_the_page_counted_is_not_counted_again() {
        let mut s = minutes(5);
        s.tick(&tick("10:00:01", dec!(100), Some(900)));
        s.tick(&tick("10:00:02", dec!(100), Some(1000)));
        let page = |volume| {
            let values = (dec!(100), dec!(100), dec!(100), dec!(100), volume);
            vec![bar(at("10:00"), values)]
        };
        s.newest(page(200), at("10:01"));
        s.tick(&tick("10:01:01", dec!(100), Some(1110)));
        assert_eq!(s.bars()[0].volume, 210);
        // Nor when the page brings the candle itself.
        let mut s = minutes(5);
        s.tick(&tick("09:59:59", dec!(100), Some(900)));
        s.newest(page(200), at("10:01"));
        s.tick(&tick("10:01:01", dec!(100), Some(1110)));
        assert_eq!(s.bars()[1].volume, 210);
    }

    #[test]
    fn a_finished_candle_replaces_ours() {
        let mut s = minutes(1);
        s.tick(&tick("10:00:30", dec!(100), Some(50)));
        s.tick(&tick("10:01:00", dec!(102), Some(52)));
        let whole = (dec!(99), dec!(101), dec!(98), dec!(100.5), 25);
        let joined = s.newest(vec![bar(at("10:00"), whole)], at("10:01:01"));
        assert_eq!(joined, Joined::Kept);
        let ours = (dec!(102), dec!(102), dec!(102), dec!(102), 2);
        assert_eq!(
            s.bars().iter().map(values).collect::<Vec<_>>(),
            [whole, ours]
        );
    }

    #[test]
    fn of_the_candle_forming_both_halves_count() {
        let mut s = minutes(5);
        s.tick(&tick("10:03:30", dec!(105), Some(50)));
        s.tick(&tick("10:03:31", dec!(104), Some(51)));
        let theirs = (dec!(100), dec!(103), dec!(99), dec!(101), 30);
        s.newest(vec![bar(at("10:00"), theirs)], at("10:03:32"));
        let both = (dec!(100), dec!(105), dec!(99), dec!(104), 30);
        assert_eq!(values(&s.bars()[0]), both);
    }

    #[test]
    fn a_minute_the_page_lacks_is_kept() {
        let mut s = minutes(1);
        s.newest(
            vec![flat("10:00", dec!(1)), flat("10:01", dec!(2))],
            at("10:02"),
        );
        s.newest(
            vec![flat("10:00", dec!(3)), flat("10:02", dec!(4))],
            at("10:03"),
        );
        assert_eq!(starts(&s), [at("10:00"), at("10:01"), at("10:02")]);
        assert_eq!(s.bars()[0].close, dec!(3));
    }

    #[test]
    fn a_gap_starts_again() {
        let mut s = minutes(1);
        s.newest(
            vec![flat("10:00", dec!(1)), flat("10:01", dec!(2))],
            at("10:02"),
        );
        let later = vec![flat("29 09:15", dec!(3)), flat("29 09:16", dec!(4))];
        assert_eq!(s.newest(later, at("29 09:17")), Joined::Restarted);
        assert_eq!(starts(&s), [at("29 09:15"), at("29 09:16")]);
        // Nothing new is no gap.
        assert_eq!(s.newest(vec![], at("29 09:17")), Joined::Kept);
        assert_eq!(s.bars().len(), 2);
    }

    #[test]
    fn a_tick_after_a_long_sleep_hides_no_gap() {
        let mut s = minutes(1);
        s.newest(vec![flat("10:00", dec!(1))], at("10:01"));
        s.tick(&tick("30 10:00:10", dec!(5), Some(1)));
        let page = vec![flat("29 09:15", dec!(3)), flat("30 09:59", dec!(4))];
        assert_eq!(s.newest(page, at("30 10:00:11")), Joined::Restarted);
        let left = [at("29 09:15"), at("30 09:59"), at("30 10:00")];
        assert_eq!(starts(&s), left);
    }

    #[test]
    fn older_candles_go_in_front() {
        let mut s = minutes(15);
        s.newest(vec![flat("29 09:15", dec!(3))], at("29 09:20"));
        s.older(vec![
            flat("15:00", dec!(1)),
            flat("15:15", dec!(2)),
            flat("29 09:15", dec!(9)),
        ]);
        assert_eq!(starts(&s), [at("15:00"), at("15:15"), at("29 09:15")]);
        assert_eq!(s.bars()[2].close, dec!(3));
    }

    #[test]
    fn a_daily_candle_follows_the_ticks() {
        let mut s = series(Interval::Day);
        // Stamped 00:00 UTC of its date.
        let day = |d: &str| format!("2026-12-{d}T00:00:00Z").parse().unwrap();
        let monday = (dec!(100), dec!(101), dec!(99), dec!(100), 1000);
        s.newest(vec![bar(day("28"), monday)], at("12:00"));
        s.tick(&tick("12:00:01", dec!(102), Some(1500)));
        s.tick(&tick("12:00:02", dec!(101), None));
        let moved = (dec!(100), dec!(102), dec!(99), dec!(101), 1500);
        assert_eq!(values(&s.bars()[0]), moved);
        s.tick(&tick("29 09:15:03", dec!(104), Some(40)));
        assert_eq!(starts(&s), [day("28"), day("29")]);
        assert_eq!(s.bars()[1].volume, 40);
    }

    #[test]
    fn the_next_candle_ends_on_time_or_at_the_close() {
        let end = |interval, time: &str| series(interval).next_end(at(time)).unwrap();
        let five = Interval::Minutes(5);
        assert_eq!(end(five, "10:03"), at("10:05"));
        assert_eq!(end(Interval::Minutes(60), "15:20"), at("15:30"));
        assert_eq!(end(Interval::Day, "10:03"), at("15:30"));
        // Outside a session it is the first one of the next.
        assert_eq!(end(five, "15:30"), at("29 09:20"));
        assert_eq!(end(Interval::Day, "09:00"), at("15:30"));
        assert_eq!(end(five, "27 12:00"), at("09:20"));
    }
}
