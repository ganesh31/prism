//! Which candles are on screen and where, and what the axes say. All of it
//! is arithmetic: x and y are in points from the plot's top left.

use std::ops::Range;

use chrono::{DateTime, Datelike, Duration, Timelike, Utc};
use prism_core::{Candle, ist};
use rust_decimal::Decimal;
use rust_decimal::prelude::{FromPrimitive as _, ToPrimitive as _};

use super::series::Interval;

/// How wide a candle with its gap can be.
const NARROWEST: f32 = 1.;
const WIDEST: f32 = 60.;
/// Panning leaves this many candles in view.
const LEFT_IN_VIEW: usize = 5;
/// Between two labels of an axis, at least.
const PRICES_APART: f32 = 40.;
const TIMES_APART: f32 = 70.;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct View {
    /// The width of a candle with its gap.
    pub bar: f32,
    /// Room between the last candle and the right edge, in candles. Negative
    /// once panned back.
    pub ahead: f64,
}

impl Default for View {
    fn default() -> Self {
        Self { bar: 8., ahead: 4. }
    }
}

impl View {
    /// How many candles fit.
    fn fits(&self, width: f32) -> f64 {
        f64::from(width) / f64::from(self.bar)
    }

    /// The place at `x`, counted in candles from the first one's left edge.
    fn place(&self, x: f32, width: f32, count: usize) -> f64 {
        count as f64 + self.ahead - self.fits(width - x)
    }

    /// The candles in view, also those cut off at an edge.
    pub fn visible(&self, width: f32, count: usize) -> Range<usize> {
        // A hair's breadth is not in view.
        let place = |x| self.place(x, width, count);
        let end = ((place(width) - 1e-6).ceil().max(0.) as usize).min(count);
        let start = (place(0.) + 1e-6).floor().max(0.) as usize;
        start.min(end)..end
    }

    /// The middle of a candle.
    pub fn x(&self, index: usize, width: f32, count: usize) -> f32 {
        let from_right = count as f64 - index as f64 - 0.5 + self.ahead;
        width - (from_right * f64::from(self.bar)) as f32
    }

    /// The candle at `x`.
    pub fn index_at(&self, x: f32, width: f32, count: usize) -> Option<usize> {
        let place = self.place(x, width, count);
        (place >= 0. && place < count as f64).then_some(place as usize)
    }

    /// Leaves some candles in view.
    pub fn stop(&mut self, width: f32, count: usize) {
        let fits = self.fits(width);
        let left = (LEFT_IN_VIEW.min(count) as f64).min(fits.floor());
        let most = (fits - left).max(0.);
        self.ahead = self.ahead.clamp((left - count as f64).min(0.), most);
    }

    /// Moves the candles to the right by `dx`.
    pub fn pan(&mut self, dx: f32, width: f32, count: usize) {
        self.ahead -= f64::from(dx) / f64::from(self.bar);
        self.stop(width, count);
    }

    /// Makes the candles `factor` times as wide around `at`. Zooming out opens
    /// no more room after the latest candle than there is at first.
    pub fn zoom(&mut self, factor: f32, at: f32, width: f32, count: usize) {
        let under = self.place(at, width, count);
        self.bar = (self.bar * factor).clamp(NARROWEST, WIDEST);
        let room = self.ahead.max(Self::default().ahead);
        self.ahead = under - count as f64 + self.fits(width - at);
        if factor < 1. {
            self.ahead = self.ahead.min(room);
        }
        self.stop(width, count);
    }

    /// Whether the latest candle stays in view as new ones come.
    pub fn follows(&self) -> bool {
        self.ahead >= 0.
    }

    /// Candles were added after the ones in view.
    pub fn added(&mut self, bars: usize) {
        if !self.follows() {
            self.ahead -= bars as f64;
        }
    }

    /// Whether fewer candles are left of the view than fit in it.
    pub fn wants_older(&self, width: f32, count: usize) -> bool {
        (self.visible(width, count).start as f64) < self.fits(width)
    }

    /// Lets these places, counted in candles, fill the width. At a zoom limit
    /// the last of them is at the right edge.
    pub fn show(&mut self, places: Range<f64>, width: f32, count: usize) {
        let bar = f64::from(width) / (places.end - places.start).max(1.);
        self.bar = (bar as f32).clamp(NARROWEST, WIDEST);
        self.ahead = places.end - count as f64;
        self.stop(width, count);
    }
}

/// The prices from the bottom to the top of the plot.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Scale {
    pub low: Decimal,
    pub high: Decimal,
}

impl Scale {
    /// Fits the candles with a little room; `None` without any.
    pub fn fit(bars: &[Candle]) -> Option<Self> {
        let low = bars.iter().map(|c| c.low).min()?;
        let high = bars.iter().map(|c| c.high).max()?;
        let room = match high - low {
            // Nothing moved: around a price of any size there is some room.
            flat if flat.is_zero() => (high / Decimal::from(500)).max(Decimal::new(5, 2)),
            range => range / Decimal::from(20),
        };
        Some(Self {
            low: low - room,
            high: high + room,
        })
    }

    pub fn y(&self, price: Decimal, height: f32) -> f32 {
        let down = (self.high - price) / (self.high - self.low);
        down.to_f32().unwrap_or_default() * height
    }

    /// To a paisa.
    pub fn price_at(&self, y: f32, height: f32) -> Decimal {
        let down = Decimal::from_f32(y / height).unwrap_or_default();
        (self.high - (self.high - self.low) * down).round_dp(2)
    }

    /// Round prices for the axis, from the lowest.
    pub fn lines(&self, height: f32) -> Vec<Decimal> {
        let Some(most) = Decimal::from_f32(height / PRICES_APART).filter(|n| !n.is_zero()) else {
            return vec![];
        };
        let least = (self.high - self.low) / most;
        // 0.01, 0.02, 0.05, 0.1, 0.2, 0.25, 0.5, 1, 2, 2.5, 5, 10 and so on.
        let powers = (0..).map(|n| Decimal::new(1, 2) * Decimal::from(10u64.pow(n)));
        let steps = powers.flat_map(|power| {
            [10, 20, 25, 50].map(|tenths| (power * Decimal::new(tenths, 1)).normalize())
        });
        let step = steps
            .filter(|step| step.scale() <= 2)
            .find(|step| *step >= least)
            .expect("there is always a larger one");
        let first = (self.low / step).ceil() * step;
        let lines = std::iter::successors(Some(first), |line| Some(line + step));
        lines.take_while(|line| *line <= self.high).collect()
    }
}

/// The labels of the time axis: where the years, months, days and hours
/// begin, the longest first, as many as there is room for. Oldest first.
pub fn time_labels(
    bars: &[Candle],
    shown: Range<usize>,
    interval: Interval,
    x: impl Fn(usize) -> f32,
) -> Vec<(usize, String)> {
    let begins = |i: usize| {
        let before = periods(bars.get(i.checked_sub(1)?)?.time);
        let now = periods(bars.get(i)?.time);
        now.iter()
            .zip(before)
            .position(|(now, before)| *now != before)
    };
    let mut found: Vec<_> = shown.filter_map(|i| Some((begins(i)?, i))).collect();
    // A part of an hour is labelled only where all such parts have room.
    if let Interval::Minutes(minutes) = interval {
        let bar = (x(1) - x(0)).abs();
        let fits = |part: u32| part as f32 / minutes as f32 * bar >= TIMES_APART;
        found.retain(|(period, _)| match period {
            4 => fits(30),
            5 => fits(15),
            6 => fits(5),
            7 => fits(1),
            _ => true,
        });
    }
    found.sort_unstable();
    let mut kept: Vec<(usize, usize)> = Vec::new();
    for (period, i) in found {
        let place = kept.partition_point(|(other, _)| *other < i);
        let free = |other: Option<&(usize, usize)>| {
            other.is_none_or(|(other, _)| (x(*other) - x(i)).abs() >= TIMES_APART)
        };
        if free(kept.get(place)) && free(place.checked_sub(1).and_then(|p| kept.get(p))) {
            kept.insert(place, (i, period));
        }
    }
    let label = |(i, period): (usize, usize)| {
        let format = match (interval, period) {
            (Interval::Day, 0) => "%Y",
            (Interval::Day, 1) => "%b",
            (Interval::Day, _) => "%-d",
            (_, 0..=2) => "%-d %b",
            _ => "%H:%M",
        };
        let time = bars[i].time.with_timezone(&ist());
        (i, time.format(format).to_string())
    };
    kept.into_iter().map(label).collect()
}

/// What tells its year, month, day, hour, half hour, quarter, five minutes
/// and minute from those of the candle before.
fn periods(time: DateTime<Utc>) -> [u32; 8] {
    let time = time.with_timezone(&ist());
    let minute = time.minute();
    [
        time.year().unsigned_abs(),
        time.month(),
        time.day(),
        time.hour(),
        minute / 30,
        minute / 15,
        minute / 5,
        minute,
    ]
}

/// A stretch of time that one chart shows, for the others to show too.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stretch {
    pub start: DateTime<Utc>,
    pub end: End,
    /// Of the chart it is from.
    pub interval: Interval,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum End {
    At(DateTime<Utc>),
    /// The latest candle and this much room after it, in candles.
    Latest(f64),
}

/// How long a candle is. A day's holds its whole session.
fn length(interval: Interval) -> Duration {
    Duration::minutes(match interval {
        Interval::Minutes(n) => n.into(),
        Interval::Day => 24 * 60,
    })
}

/// The time at a place, counted in candles; `None` without any.
fn time_at(place: f64, bars: &[Candle], interval: Interval) -> Option<DateTime<Utc>> {
    let i = (place.max(0.) as usize).min(bars.len().checked_sub(1)?);
    let into = (place - i as f64).clamp(0., 1.) * length(interval).num_milliseconds() as f64;
    Some(bars[i].time + Duration::milliseconds(into as i64))
}

/// The place of a time, counted in candles. One between two candles is where
/// they meet.
fn place_at(time: DateTime<Utc>, bars: &[Candle], interval: Interval) -> f64 {
    let begun = bars.partition_point(|bar| bar.time <= time);
    let Some(last) = begun.checked_sub(1) else {
        return 0.;
    };
    let into = (time - bars[last].time).num_milliseconds() as f64;
    last as f64 + (into / length(interval).num_milliseconds() as f64).min(1.)
}

impl View {
    /// The time in view; `None` without candles.
    pub fn stretch(&self, width: f32, bars: &[Candle], interval: Interval) -> Option<Stretch> {
        let at = |x| time_at(self.place(x, width, bars.len()), bars, interval);
        Some(Stretch {
            start: at(0.)?,
            end: match self.follows() {
                true => End::Latest(self.ahead),
                false => End::At(at(width)?),
            },
            interval,
        })
    }

    /// Shows another chart's stretch of time, as near as this one can. What is
    /// before the first candle is left out.
    pub fn follow(&mut self, stretch: &Stretch, width: f32, bars: &[Candle], interval: Interval) {
        let count = bars.len();
        let mut start = place_at(stretch.start, bars, interval);
        let mut end = match stretch.end {
            End::Latest(room) => count as f64 + room,
            End::At(time) => place_at(time, bars, interval),
        };
        // A part of a longer candle shows all of it.
        if length(interval) > length(stretch.interval) {
            (start, end) = (start.floor(), end.ceil());
        }
        // There may be no candles for it here, or not yet.
        if end - start >= 1. {
            return self.show(start..end, width, count);
        }
        self.ahead = end - count as f64;
        self.stop(width, count);
    }
}

/// The candle that another chart's candle of this time is part of, or else
/// the first one that is part of it.
pub fn same_time(
    bars: &[Candle],
    interval: Interval,
    (time, of): (DateTime<Utc>, Interval),
) -> Option<usize> {
    let next = bars.partition_point(|bar| bar.time <= time);
    let around = next.checked_sub(1);
    let around = around.filter(|i| time < bars[*i].time + length(interval));
    let within = || bars.get(next).filter(|bar| bar.time < time + length(of));
    around.or_else(|| within().map(|_| next))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use rust_decimal_macros::dec;

    const WIDTH: f32 = 800.;

    fn candle(time: DateTime<Utc>, low: Decimal, high: Decimal) -> Candle {
        Candle {
            time,
            open: low,
            high,
            low,
            close: high,
            volume: 1,
        }
    }

    fn prices(low: Decimal, high: Decimal) -> Vec<Candle> {
        vec![candle(DateTime::UNIX_EPOCH, low, high)]
    }

    fn utc(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    #[test]
    fn the_latest_candle_is_in_view_at_first() {
        let view = View::default();
        assert_eq!(view.visible(WIDTH, 1000), 904..1000);
        assert_eq!(view.x(999, WIDTH, 1000), 764.);
        assert!(view.follows());
        // Few of them stand on the right.
        assert_eq!(view.visible(WIDTH, 3), 0..3);
        assert_eq!(view.visible(WIDTH, 0), 0..0);
    }

    #[test]
    fn a_place_has_its_candle() {
        let view = View::default();
        assert_eq!(view.index_at(764., WIDTH, 1000), Some(999));
        assert_eq!(view.index_at(761., WIDTH, 1000), Some(999));
        assert_eq!(view.index_at(759., WIDTH, 1000), Some(998));
        assert_eq!(view.index_at(790., WIDTH, 1000), None, "after the last");
        assert_eq!(view.index_at(10., WIDTH, 3), None, "before the first");
    }

    #[test]
    fn panning_stops_with_candles_in_view() {
        for (count, left) in [(1000, 5), (3, 3), (1, 1)] {
            for far in [1e6, -1e6] {
                let mut view = View::default();
                view.pan(far, WIDTH, count);
                let visible = view.visible(WIDTH, count);
                assert!(visible.len() >= left, "{far} of {count}: {visible:?}");
                assert!(visible.len() <= left + 1, "{far} of {count}: {visible:?}");
            }
        }
        let mut view = View::default();
        view.pan(100., WIDTH, 0);
        assert!(view.ahead.is_finite());
    }

    #[test]
    fn a_drag_moves_the_candles_as_far() {
        let mut view = View::default();
        view.pan(80., WIDTH, 1000);
        assert_eq!(view.x(900, WIDTH, 1000), 52.);
        assert!(!view.follows());
    }

    #[test]
    fn zoom_keeps_the_candle_under_the_pointer() {
        for factor in [1.5, 0.5, 100., 0.001] {
            let mut view = View::default();
            view.pan(4000., WIDTH, 1000);
            let under = view.index_at(300., WIDTH, 1000);
            view.zoom(factor, 300., WIDTH, 1000);
            assert_eq!(view.index_at(300., WIDTH, 1000), under, "{factor}");
            assert!((NARROWEST..=WIDEST).contains(&view.bar), "{}", view.bar);
        }
    }

    #[test]
    fn a_new_candle_moves_only_a_view_that_follows() {
        let mut view = View::default();
        view.added(1);
        assert_eq!(view.visible(WIDTH, 1001).end, 1001);
        view.pan(800., WIDTH, 1001);
        let before = view.visible(WIDTH, 1001);
        view.added(3);
        assert_eq!(view.visible(WIDTH, 1004), before);
    }

    #[test]
    fn older_ones_are_wanted_near_the_start() {
        let mut view = View::default();
        assert!(!view.wants_older(WIDTH, 1000));
        assert!(view.wants_older(WIDTH, 150));
        assert!(view.wants_older(WIDTH, 0));
        view.pan(7000., WIDTH, 1000);
        assert!(view.wants_older(WIDTH, 1000));
    }

    #[test]
    fn shown_places_fill_the_width() {
        let mut view = View::default();
        view.show(100.0..140.0, WIDTH, 1000);
        assert_eq!(view.bar, 20.);
        assert_eq!(view.visible(WIDTH, 1000), 100..140);
        // Two candles can't fill it.
        view.show(100.0..102.0, WIDTH, 1000);
        assert_eq!((view.bar, view.visible(WIDTH, 1000).end), (WIDEST, 102));
        // Nor can 5,000 fit.
        view.show(0.0..5000.0, WIDTH, 5000);
        assert_eq!(view.bar, NARROWEST);
        assert_eq!(view.visible(WIDTH, 5000), 4200..5000);
        // Room after the last one is a place too.
        view.show(900.0..1010.0, WIDTH, 1000);
        assert!((view.ahead - 10.).abs() < 1e-6);
    }

    #[test]
    fn prices_fit_with_room() {
        let scale = Scale::fit(&prices(dec!(100), dec!(110))).unwrap();
        assert_eq!((scale.low, scale.high), (dec!(99.5), dec!(110.5)));
        assert_eq!(Scale::fit(&[]), None);
    }

    #[test]
    fn a_flat_day_has_a_scale() {
        for price in [dec!(100), dec!(0.05), dec!(0)] {
            let scale = Scale::fit(&prices(price, price)).unwrap();
            assert!(scale.low < price && price < scale.high, "{scale:?}");
            assert!((scale.y(price, 400.) - 200.).abs() < 0.01);
            assert!(!scale.lines(400.).is_empty());
        }
    }

    #[test]
    fn a_price_and_its_place_agree() {
        let (low, high) = (dec!(1096), dec!(1100));
        let scale = Scale { low, high };
        assert_eq!((scale.y(high, 400.), scale.y(low, 400.)), (0., 400.));
        let price = dec!(1098.40);
        assert_eq!(scale.price_at(scale.y(price, 400.), 400.), price);
    }

    #[test]
    fn price_lines_are_round() {
        let lines = |low, high, height| Scale { low, high }.lines(height);
        let half = lines(dec!(1096), dec!(1100), 400.);
        assert_eq!(half.len(), 9);
        assert_eq!(half[..3], [dec!(1096), dec!(1096.5), dec!(1097)]);
        assert_eq!(
            lines(dec!(24010), dec!(24990), 180.),
            [dec!(24250), dec!(24500), dec!(24750)]
        );
        // Never finer than a paisa.
        let fine = lines(dec!(1), dec!(1.02), 4000.);
        assert_eq!(fine, [dec!(1), dec!(1.01), dec!(1.02)]);
        assert_eq!(lines(dec!(1), dec!(2), 0.), []);
    }

    #[test]
    fn days_are_labelled_before_hours() {
        // 5m candles of Monday and Tuesday, 75 a day.
        let day = |open: &str| {
            let open = utc(open);
            (0..75).map(move |i| candle(open + Duration::minutes(5 * i), dec!(1), dec!(2)))
        };
        let bars: Vec<_> = day("2026-12-28T03:45:00Z")
            .chain(day("2026-12-29T03:45:00Z"))
            .collect();
        let x = |i: usize| i as f32 * 8.;
        let labels = time_labels(&bars, 40..150, Interval::Minutes(5), x);
        assert!(labels.contains(&(75, "29 Dec".into())), "{labels:?}");
        // 13:00 on Monday, and 11:00 on Tuesday.
        assert!(labels.contains(&(45, "13:00".into())), "{labels:?}");
        assert!(labels.contains(&(96, "11:00".into())), "{labels:?}");
        for two in labels.windows(2) {
            assert!(x(two[1].0) - x(two[0].0) >= TIMES_APART, "{two:?}");
        }
        assert!(labels.iter().all(|(i, _)| (40..150).contains(i)));
    }

    #[test]
    fn daily_candles_are_labelled_by_year_and_month() {
        let first = utc("2026-11-20T00:00:00Z");
        let bars: Vec<_> = (0..90)
            .map(|i| candle(first + Duration::days(i), dec!(1), dec!(2)))
            .collect();
        let labels = time_labels(&bars, 0..90, Interval::Day, |i| i as f32 * 8.);
        assert!(labels.contains(&(42, "2027".into())), "{labels:?}");
        assert!(labels.contains(&(11, "Dec".into())), "{labels:?}");
        assert!(labels.contains(&(73, "Feb".into())), "{labels:?}");
        assert!(time_labels(&[], 0..0, Interval::Day, |_| 0.).is_empty());
    }

    const ONE: Interval = Interval::Minutes(1);
    const FIVE: Interval = Interval::Minutes(5);

    /// Candles of both sessions on 28 and 29 December 2026.
    fn sessions(interval: Interval) -> Vec<Candle> {
        let day = |day: &str| {
            let open: DateTime<Utc> = format!("2026-12-{day}T09:15:00+05:30").parse().unwrap();
            let times: Vec<_> = match interval {
                Interval::Day => vec![format!("2026-12-{day}T00:00:00Z").parse().unwrap()],
                Interval::Minutes(n) => (0..375 / i64::from(n))
                    .map(|i| open + chrono::Duration::minutes(i * i64::from(n)))
                    .collect(),
            };
            times.into_iter().map(|time| Candle {
                time,
                open: dec!(1),
                high: dec!(1),
                low: dec!(1),
                close: dec!(1),
                volume: 1,
            })
        };
        ["28", "29"].into_iter().flat_map(day).collect()
    }

    fn view(bar: f32, ahead: f64) -> View {
        View { bar, ahead }
    }

    #[test]
    fn another_chart_shows_the_same_time() {
        // 29 Dec 09:15 to 10:15, and an hour before it on the 28th.
        let five = sessions(FIVE);
        let shown = view(20., 12. - 75.).stretch(480., &five, FIVE).unwrap();
        // As it is, in a chart like it.
        let mut same = View::default();
        same.follow(&shown, 480., &five, FIVE);
        assert_eq!(same, view(20., 12. - 75.));
        // Half as wide, each candle is too.
        same.follow(&shown, 240., &five, FIVE);
        assert_eq!(same, view(10., 12. - 75.));
        // Five times the candles, each a fifth.
        let one = sessions(ONE);
        let mut finer = View::default();
        finer.follow(&shown, 480., &one, ONE);
        assert_eq!(finer, view(4., 60. - 375.));
    }

    #[test]
    fn a_coarse_chart_shows_whole_candles_up_to_its_zoom_limit() {
        let one = sessions(ONE);
        // 11:00 to 12:00 on the 28th.
        let shown = view(8., 165. - 750.).stretch(480., &one, ONE).unwrap();
        let mut daily = View::default();
        daily.follow(&shown, 480., &sessions(Interval::Day), Interval::Day);
        assert_eq!(daily.bar, WIDEST);
        // Both are kept in view; the 28th is the last whole one otherwise.
        assert_eq!(daily.visible(480., 2), 0..2);
    }

    #[test]
    fn a_chart_at_the_latest_candle_takes_the_others_along() {
        let five = sessions(FIVE);
        let shown = view(8., 4.).stretch(480., &five, FIVE).unwrap();
        assert_eq!(shown.end, End::Latest(4.));
        let mut daily = view(8., -1.);
        daily.follow(&shown, 480., &sessions(Interval::Day), Interval::Day);
        assert!(daily.follows());
        assert_eq!(daily.ahead, 4.);
    }

    #[test]
    fn a_time_without_candles_changes_no_zoom() {
        let early = Stretch {
            start: "2026-01-01T04:00:00Z".parse().unwrap(),
            end: End::At("2026-01-02T04:00:00Z".parse().unwrap()),
            interval: FIVE,
        };
        let five = sessions(FIVE);
        let mut shown = view(8., 4.);
        shown.follow(&early, 480., &five, FIVE);
        assert_eq!(shown.bar, 8.);
        assert_eq!(shown.visible(480., five.len()), 0..LEFT_IN_VIEW);
        assert!(shown.wants_older(480., five.len()));
        assert_eq!(shown.stretch(480., &[], FIVE), None);
        shown.follow(&early, 480., &[], FIVE);
        assert!(shown.ahead.is_finite());
    }

    #[test]
    fn the_same_time_is_found_in_any_interval() {
        let (one, five) = (sessions(ONE), sessions(FIVE));
        let day = sessions(Interval::Day);
        let at = |bars: &[Candle], i: usize| bars[i].time;
        assert_eq!(same_time(&five, FIVE, (at(&one, 7), ONE)), Some(1));
        assert_eq!(same_time(&one, ONE, (at(&five, 1), FIVE)), Some(5));
        assert_eq!(
            same_time(&day, Interval::Day, (at(&one, 380), ONE)),
            Some(1)
        );
        let second = (at(&day, 1), Interval::Day);
        assert_eq!(same_time(&one, ONE, second), Some(375));
        // After the last candle, or in a gap, there is none.
        let late = at(&one, 749) + chrono::Duration::minutes(1);
        assert_eq!(same_time(&one, ONE, (late, ONE)), None);
        let night = at(&one, 374) + chrono::Duration::minutes(9);
        assert_eq!(same_time(&one, ONE, (night, ONE)), None);
        assert_eq!(same_time(&[], ONE, (night, ONE)), None);
    }

    #[test]
    fn zooming_out_opens_no_room_after_the_latest_candle() {
        // Wherever the pointer is.
        for at in [0., 500., 999.] {
            let mut latest = View::default();
            latest.zoom(0.125, at, 1000., 5000);
            assert_eq!(latest, view(1., 4.), "at {at}");
        }
        // Room that was there stays as many candles.
        let mut roomy = view(8., 30.);
        roomy.zoom(0.5, 500., 1000., 5000);
        assert_eq!(roomy.ahead, 30.);
        // From further back, the latest candle stops at the edge's room too.
        let mut back = view(8., -20.);
        back.zoom(0.125, 500., 1000., 5000);
        assert_eq!(back.ahead, 4.);
    }

    #[test]
    fn minutes_are_labelled_only_where_they_all_fit() {
        let five = sessions(FIVE);
        let labels = |bar: f32| {
            let x = |i: usize| i as f32 * bar;
            let labels = time_labels(&five, 0..five.len(), FIVE, x);
            labels.into_iter().map(|(_, text)| text).collect::<Vec<_>>()
        };
        // The last quarter of a day is 72 candles after its first one.
        assert_eq!(labels(1.)[..], ["29 Dec"]);
        assert!(labels(24.).contains(&"09:45".into()), "{:?}", labels(24.));
        assert!(!labels(20.).iter().any(|text| text.ends_with(":45")));
    }
}
