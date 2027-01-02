//! The feed bus (docs/SPEC.md, Feed bus and candles).
//!
//! Every tick is published once to the bus, so the paper broker, the risk
//! checks and the app's WebSocket all see the same prices. It is one tokio broadcast channel plus the latest
//! price per instrument.
//!
//! The sender never waits for a consumer. A consumer that falls more than
//! the channel's capacity behind loses the oldest ticks it had not read;
//! its [`Subscriber`] logs how many and carries on from the oldest tick
//! still held.

mod candles;

pub use candles::aggregate;

use chrono::{DateTime, Datelike, Duration, DurationRound, FixedOffset, NaiveDate, Utc};
use prism_calendar::{Calendar, Day, Segment};
use prism_core::{Exchange, InstrumentKey, Tick, Timeframe, ist_date};
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
use tokio::sync::broadcast::{self, error::RecvError};

/// Ticks held for consumers that are behind.
pub const DEFAULT_CAPACITY: usize = 4096;

/// During a session a last price values an order only if it is younger
/// than this.
pub const FRESH_FOR: Duration = Duration::seconds(60);

/// How long after a session ends its last ticks may still arrive.
pub const GRACE: Duration = Duration::seconds(5);

/// The last price seen for an instrument, and the tick time it came with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LatestPrice {
    pub price: Decimal,
    pub time: DateTime<Utc>,
    pub previous_close: Option<Decimal>,
}

pub struct FeedBus {
    /// Each tick with its number.
    tx: broadcast::Sender<(u64, Tick)>,
    latest: RwLock<Latest>,
}

#[derive(Default)]
struct Latest {
    prices: HashMap<InstrumentKey, LatestPrice>,
    /// The number of the last tick published; the first is 1.
    published: u64,
}

impl Default for FeedBus {
    fn default() -> Self {
        Self::new(DEFAULT_CAPACITY)
    }
}

impl FeedBus {
    /// A bus holding up to `capacity` ticks for consumers that are behind.
    ///
    /// # Panics
    ///
    /// If `capacity` is zero.
    pub fn new(capacity: usize) -> Self {
        Self {
            tx: broadcast::channel(capacity).0,
            latest: RwLock::default(),
        }
    }

    /// Records `tick` as its instrument's latest price and sends it to
    /// every consumer. Never waits for one; returns how many it reached.
    pub fn publish(&self, tick: Tick) -> usize {
        // Held through the send, so with several publishers the last tick
        // consumers see is also the latest price.
        let mut latest = self.latest.write().unwrap_or_else(PoisonError::into_inner);
        latest.published += 1;
        latest.prices.insert(
            tick.instrument.clone(),
            LatestPrice {
                price: tick.ltp,
                time: tick.time,
                previous_close: tick.previous_close,
            },
        );
        // No consumers is not an error: the latest price is still kept.
        self.tx.send((latest.published, tick)).unwrap_or(0)
    }

    /// The number of the last tick published, 0 before the first. A tick
    /// with a higher number came later.
    pub fn published(&self) -> u64 {
        let latest = self.latest.read().unwrap_or_else(PoisonError::into_inner);
        latest.published
    }

    /// A new consumer, named in the log when it falls behind. It sees ticks
    /// published from now on.
    pub fn subscribe(&self, name: &'static str) -> Subscriber {
        Subscriber {
            name,
            rx: self.tx.subscribe(),
            dropped: 0,
        }
    }

    /// The last price seen for `key`, however old.
    pub fn latest(&self, key: &InstrumentKey) -> Option<LatestPrice> {
        self.latest
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .prices
            .get(key)
            .copied()
    }

    /// The price that values a MARKET or SL-M order at `now`: during a
    /// session only one under [`FRESH_FOR`] old; outside one the last price
    /// of any age, since no ticks are expected then. A price from further
    /// ahead than that is not fresh either: one of the clocks is wrong, and
    /// it would never go stale.
    pub fn price_at(
        &self,
        key: &InstrumentKey,
        now: DateTime<Utc>,
        in_session: bool,
    ) -> Option<Decimal> {
        let latest = self.latest(key)?;
        let fresh = (now - latest.time).abs() < FRESH_FOR;
        (fresh || !in_session).then_some(latest.price)
    }
}

/// One consumer of the bus.
pub struct Subscriber {
    name: &'static str,
    rx: broadcast::Receiver<(u64, Tick)>,
    dropped: u64,
}

impl Subscriber {
    /// The next tick, or `None` once the bus is gone. If this consumer fell
    /// behind, the ticks it missed are logged and skipped.
    pub async fn recv(&mut self) -> Option<Tick> {
        self.recv_numbered().await.map(|(_, tick)| tick)
    }

    /// As [`Self::recv`], with the tick's number (see [`FeedBus::published`]).
    pub async fn recv_numbered(&mut self) -> Option<(u64, Tick)> {
        loop {
            match self.rx.recv().await {
                Ok(numbered) => return Some(numbered),
                Err(RecvError::Lagged(n)) => {
                    self.dropped += n;
                    tracing::warn!(
                        consumer = self.name,
                        dropped = n,
                        dropped_total = self.dropped,
                        "slow feed consumer: dropped old ticks"
                    );
                }
                Err(RecvError::Closed) => return None,
            }
        }
    }

    /// Ticks this consumer has missed so far.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }
}

/// What the OMS asks to value MARKET and SL-M orders, and positions.
pub trait LastPrice: Send + Sync {
    /// A price fit to value an order now, or `None`.
    fn last_price(&self, key: &InstrumentKey) -> Option<Decimal>;

    /// The last price of any age, to value a position.
    fn latest(&self, key: &InstrumentKey) -> Option<Decimal> {
        self.last_price(key)
    }
}

/// No prices: every MARKET and SL-M order is refused.
pub struct NoPrices;

impl LastPrice for NoPrices {
    fn last_price(&self, _: &InstrumentKey) -> Option<Decimal> {
        None
    }
}

type InSession = dyn Fn(&InstrumentKey, DateTime<Utc>) -> bool + Send + Sync;

/// The bus's prices for orders, judged by the wall clock and `in_session`.
pub struct OrderPrices {
    bus: Arc<FeedBus>,
    in_session: Box<InSession>,
}

impl OrderPrices {
    pub fn new(
        bus: Arc<FeedBus>,
        in_session: impl Fn(&InstrumentKey, DateTime<Utc>) -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            bus,
            in_session: Box::new(in_session),
        }
    }
}

impl LastPrice for OrderPrices {
    fn last_price(&self, key: &InstrumentKey) -> Option<Decimal> {
        let now = Utc::now();
        self.bus.price_at(key, now, (self.in_session)(key, now))
    }

    fn latest(&self, key: &InstrumentKey) -> Option<Decimal> {
        self.bus.latest(key).map(|l| l.price)
    }
}

fn ist() -> FixedOffset {
    FixedOffset::east_opt(5 * 3600 + 30 * 60).expect("+05:30 is a valid offset")
}

/// Whether an instrument's segment is trading, from the market calendar.
pub struct MarketHours {
    calendar: Calendar,
    warned: AtomicBool,
}

impl MarketHours {
    pub fn new(calendar: Calendar) -> Self {
        Self {
            calendar,
            warned: AtomicBool::new(false),
        }
    }

    /// In a year the calendar does not cover, normal weekday hours are
    /// assumed, with one warning per run. On a holiday it does not know,
    /// that refuses an order for want of a fresh price rather than valuing
    /// it at an old one.
    pub fn in_session(&self, key: &InstrumentKey, now: DateTime<Utc>) -> bool {
        // Not in the calendar (nor in the MVP): always ask for a fresh price.
        let Some(segment) = segment(key) else {
            return true;
        };
        let local = now.with_timezone(&ist());
        let (day, assumed) = self.calendar.day_or_regular(local.date_naive(), segment);
        if assumed && !self.warned.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                year = local.year(),
                "the market calendar does not cover this year: holidays are not known, assuming normal weekday hours"
            );
        }
        matches!(day, Day::Open { session, .. } if session.contains(local.time()))
    }

    /// When `key`'s session on `date` (IST) opens and closes; `None` on a
    /// day without one, or for an exchange the calendar does not have. A
    /// year it does not cover is taken as normal weekdays.
    pub fn session_on(
        &self,
        key: &InstrumentKey,
        date: NaiveDate,
    ) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        let (day, _) = self.calendar.day_or_regular(date, segment(key)?);
        let Day::Open { session, .. } = day else {
            return None;
        };
        let utc = |t| {
            let at = date.and_time(t).and_local_timezone(ist()).single();
            at.expect("IST has no gaps").to_utc()
        };
        Some((utc(session.open), utc(session.close)))
    }

    /// When the first bar of `date`'s session starts, `None` without one.
    /// Bars of minutes go by the clock: a session that opens at 14:20 has
    /// its first 15m bar at 14:15.
    pub fn first_bar(
        &self,
        key: &InstrumentKey,
        tf: Timeframe,
        date: NaiveDate,
    ) -> Option<DateTime<Utc>> {
        let (open, _) = self.session_on(key, date)?;
        let size = Duration::minutes(tf.minutes()?.into());
        // IST is a whole number of quarter hours from UTC.
        open.duration_trunc(size).ok()
    }

    /// The bar of `minutes` that `at` falls in: its start, and its end, which
    /// is never after the close. `None` outside a session, and at its close.
    pub fn bar(
        &self,
        key: &InstrumentKey,
        minutes: u32,
        at: DateTime<Utc>,
    ) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        let date = ist_date(at);
        let (open, close) = self.session_on(key, date)?;
        if at < open || at >= close {
            return None;
        }
        let first = self.first_bar(key, Timeframe::dividing(minutes), date)?;
        let into = (at - first).num_minutes() % i64::from(minutes);
        let start = (at - Duration::minutes(into))
            .duration_trunc(Duration::minutes(1))
            .ok()?;
        Some((start, close.min(start + Duration::minutes(minutes.into()))))
    }

    /// The minutes of a full session around `date`: the longest of the two
    /// weeks up to it, since a holiday or a special session is shorter.
    pub fn full_session(&self, key: &InstrumentKey, date: NaiveDate) -> Option<i64> {
        (0..15)
            .filter_map(|back| self.session_on(key, date - chrono::Days::new(back)))
            .map(|(open, close)| (close - open).num_minutes())
            .max()
    }
}

/// The calendar segment `key` trades in, if the calendar has it.
fn segment(key: &InstrumentKey) -> Option<Segment> {
    match key.exchange {
        Exchange::Nfo => Some(Segment::Fno),
        Exchange::Nse | Exchange::NseIndex => Some(Segment::Cash),
        Exchange::Bse | Exchange::Bfo | Exchange::Cds | Exchange::Bcd | Exchange::Mcx => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().into()
    }

    fn infy() -> InstrumentKey {
        InstrumentKey::new(Exchange::Nse, "INFY")
    }

    /// The bar around an IST time, as IST times.
    fn bar(key: &InstrumentKey, minutes: u32, time: &str) -> Option<(String, String)> {
        let hours = MarketHours::new(Calendar::nse());
        let (start, end) = hours.bar(key, minutes, at(&format!("{time}+05:30")))?;
        let show = |t: DateTime<Utc>| t.with_timezone(&ist()).format("%H:%M").to_string();
        Some((show(start), show(end)))
    }

    #[test]
    fn bars_count_from_the_open_and_end_by_the_close() {
        let is = |start: &str, end: &str| Some((start.to_owned(), end.to_owned()));
        let bar = |minutes, time| bar(&infy(), minutes, time);
        assert_eq!(bar(60, "2026-12-28T09:15:00"), is("09:15", "10:15"));
        assert_eq!(bar(60, "2026-12-28T10:14:59"), is("09:15", "10:15"));
        assert_eq!(bar(60, "2026-12-28T10:15:00"), is("10:15", "11:15"));
        assert_eq!(bar(60, "2026-12-28T15:29:59"), is("15:15", "15:30"));
        assert_eq!(bar(1, "2026-12-28T12:00:30"), is("12:00", "12:01"));
        // Muhurat trading opens at 14:20, and Nuvama's bars go by the clock.
        assert_eq!(bar(15, "2026-11-08T14:20:00"), is("14:15", "14:30"));
        assert_eq!(bar(60, "2026-11-08T14:20:00"), is("14:15", "15:15"));
        assert_eq!(bar(5, "2026-11-08T14:20:00"), is("14:20", "14:25"));
    }

    #[test]
    fn there_is_no_bar_outside_a_session() {
        for time in [
            "2026-12-28T09:14:59",
            "2026-12-28T15:30:00",
            "2026-12-25T12:00:00",
            "2026-12-27T12:00:00",
        ] {
            assert_eq!(bar(&infy(), 5, time), None, "{time}");
        }
        let future = InstrumentKey::new(Exchange::Nfo, "NIFTY26DECFUT");
        assert!(bar(&future, 5, "2026-12-28T15:30:00").is_some());
    }

    fn tick(ltp: Decimal, time: &str) -> Tick {
        Tick {
            instrument: infy(),
            ltp,
            volume: None,
            time: at(time),
            previous_close: None,
        }
    }

    #[tokio::test]
    async fn every_consumer_sees_the_same_ticks() {
        let bus = FeedBus::new(16);
        let mut chart = bus.subscribe("chart");
        let mut paper = bus.subscribe("paper");
        for (i, p) in [dec!(1500), dec!(1501), dec!(1499.5)]
            .into_iter()
            .enumerate()
        {
            assert_eq!(bus.publish(tick(p, &format!("2026-12-21T04:00:0{i}Z"))), 2);
        }
        for sub in [&mut chart, &mut paper] {
            let mut seen = Vec::new();
            for _ in 0..3 {
                seen.push(sub.recv().await.unwrap().ltp);
            }
            assert_eq!(seen, [dec!(1500), dec!(1501), dec!(1499.5)]);
            assert_eq!(sub.dropped(), 0);
        }
    }

    #[tokio::test]
    async fn ticks_are_numbered_in_the_order_sent() {
        let bus = FeedBus::new(2);
        assert_eq!(bus.published(), 0);
        let mut late = bus.subscribe("late");
        for ltp in [dec!(100), dec!(101), dec!(102)] {
            bus.publish(tick(ltp, "2026-12-21T10:00:00+05:30"));
        }
        assert_eq!(bus.published(), 3);
        // The first was dropped; the numbers of the rest do not move.
        for (number, ltp) in [(2, dec!(101)), (3, dec!(102))] {
            let (n, t) = late.recv_numbered().await.unwrap();
            assert_eq!((n, t.ltp), (number, ltp));
        }
    }

    #[tokio::test]
    async fn a_lagging_consumer_drops_old_ticks_and_never_blocks_the_sender() {
        let bus = FeedBus::new(4);
        let mut fast = bus.subscribe("fast");
        let mut slow = bus.subscribe("slow");
        // The sender runs ten ticks ahead of `slow` without waiting.
        for i in 0..10 {
            bus.publish(tick(Decimal::from(1000 + i), "2026-12-21T04:00:00Z"));
            assert_eq!(fast.recv().await.unwrap().ltp, Decimal::from(1000 + i));
        }
        // `slow` lost the six oldest and resumes at the oldest still held.
        assert_eq!(slow.recv().await.unwrap().ltp, dec!(1006));
        assert_eq!(slow.dropped(), 6);
        for want in [dec!(1007), dec!(1008), dec!(1009)] {
            assert_eq!(slow.recv().await.unwrap().ltp, want);
        }
        assert_eq!(fast.dropped(), 0);
    }

    #[tokio::test]
    async fn concurrent_publishers_leave_consumers_at_the_latest_price() {
        let bus = FeedBus::new(4096);
        let mut sub = bus.subscribe("chart");
        std::thread::scope(|s| {
            for t in 0..4 {
                let bus = &bus;
                s.spawn(move || {
                    for i in 0..500 {
                        let p = Decimal::from(t * 1000 + i);
                        bus.publish(tick(p, "2026-12-21T04:00:00Z"));
                    }
                });
            }
        });
        let mut last = None;
        for _ in 0..2000 {
            last = sub.recv().await.map(|t| t.ltp);
        }
        assert_eq!(last, bus.latest(&infy()).map(|l| l.price));
    }

    #[tokio::test]
    async fn a_consumer_ends_when_the_bus_is_gone() {
        let bus = FeedBus::new(4);
        let mut sub = bus.subscribe("chart");
        drop(bus);
        assert!(sub.recv().await.is_none());
    }

    #[test]
    fn the_latest_price_map_tracks_the_last_tick() {
        let bus = FeedBus::new(4);
        assert_eq!(bus.latest(&infy()), None);
        // Kept even with no consumers.
        assert_eq!(bus.publish(tick(dec!(1500), "2026-12-21T04:00:00Z")), 0);
        bus.publish(tick(dec!(1502.05), "2026-12-21T04:00:01Z"));
        assert_eq!(
            bus.latest(&infy()),
            Some(LatestPrice {
                price: dec!(1502.05),
                time: at("2026-12-21T04:00:01Z"),
                previous_close: None,
            })
        );
        assert_eq!(bus.latest(&InstrumentKey::new(Exchange::Nse, "TCS")), None);
    }

    #[test]
    fn a_price_values_orders_only_while_fresh_in_a_session() {
        let bus = FeedBus::new(4);
        bus.publish(tick(dec!(1500), "2026-12-21T04:00:00Z"));
        let price = |now: &str, in_session| bus.price_at(&infy(), at(now), in_session);
        assert_eq!(price("2026-12-21T04:00:59Z", true), Some(dec!(1500)));
        assert_eq!(price("2026-12-21T04:01:00Z", true), None);
        // An exchange clock a little ahead is fine; far ahead is not.
        assert_eq!(price("2026-12-21T03:59:55Z", true), Some(dec!(1500)));
        assert_eq!(price("2026-12-21T03:59:00Z", true), None);
        // Outside a session the last price counts at any age.
        assert_eq!(price("2026-12-21T12:00:00Z", false), Some(dec!(1500)));
        assert_eq!(
            bus.price_at(
                &InstrumentKey::new(Exchange::Nse, "TCS"),
                at("2026-12-21T04:00:01Z"),
                false
            ),
            None
        );
    }

    #[test]
    fn market_hours_follow_the_calendar_per_segment() {
        let hours = MarketHours::new(Calendar::nse());
        let fut = InstrumentKey::new(Exchange::Nfo, "NIFTY29DEC26FUT");
        let nifty = InstrumentKey::new(Exchange::NseIndex, "NIFTY");
        let cash = |t: &str| hours.in_session(&infy(), at(t));
        let fno = |t: &str| hours.in_session(&fut, at(t));
        // Monday 21 December 2026.
        assert!(!cash("2026-12-21T03:44:59Z")); // 09:14:59 IST
        assert!(cash("2026-12-21T03:45:00Z")); // 09:15
        assert!(cash("2026-12-21T09:59:59Z")); // 15:29:59
        assert!(!cash("2026-12-21T10:00:00Z")); // 15:30
        assert!(!hours.in_session(&nifty, at("2026-12-21T10:00:00Z")));
        // F&O runs to 15:45.
        assert!(fno("2026-12-21T10:14:59Z"));
        assert!(!fno("2026-12-21T10:15:00Z"));
        // A Saturday, Christmas, and Budget day on a Sunday.
        assert!(!cash("2026-12-26T04:30:00Z"));
        assert!(!cash("2026-12-25T04:30:00Z"));
        assert!(cash("2026-02-01T04:30:00Z"));
        // Not an NSE segment: a fresh price is needed at any hour.
        let mcx = InstrumentKey::new(Exchange::Mcx, "GOLD");
        assert!(hours.in_session(&mcx, at("2026-12-26T04:30:00Z")));
        // 2035 is not covered: normal weekdays, with the warning given.
        assert!(!hours.warned.load(Ordering::Relaxed));
        assert!(fno("2035-01-01T10:14:59Z"));
        assert!(!cash("2035-01-06T04:30:00Z"));
        assert!(hours.warned.load(Ordering::Relaxed));
    }

    #[test]
    fn an_old_price_values_a_position_but_not_an_order() {
        let bus = Arc::new(FeedBus::new(16));
        bus.publish(tick(dec!(1500), "2020-12-24T04:30:00Z"));
        let prices = OrderPrices::new(bus, |_, _| true);
        assert_eq!(prices.last_price(&infy()), None);
        assert_eq!(prices.latest(&infy()), Some(dec!(1500)));
    }
}
