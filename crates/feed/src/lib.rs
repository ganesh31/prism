//! The feed bus (docs/SPEC.md, Feed bus, candles and replay).
//!
//! Every tick, live or replayed, is published once here, so the candle
//! builder, the paper broker, the risk checks and the app's WebSocket all
//! see the same prices. It is one tokio broadcast channel plus the latest
//! price per instrument.
//!
//! The sender never waits for a consumer. A consumer that falls more than
//! the channel's capacity behind loses the oldest ticks it had not read;
//! its [`Subscriber`] logs how many and carries on from the oldest tick
//! still held.

use chrono::{DateTime, Datelike, Duration, FixedOffset, NaiveTime, Utc, Weekday};
use prism_core::{InstrumentKey, Tick};
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::sync::{Arc, PoisonError, RwLock};
use tokio::sync::broadcast::{self, error::RecvError};

/// Ticks held for consumers that are behind.
pub const DEFAULT_CAPACITY: usize = 4096;

/// During a session a last price values an order only if it is younger
/// than this.
pub const FRESH_FOR: Duration = Duration::seconds(60);

/// The last price seen for an instrument, and the tick time it came with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LatestPrice {
    pub price: Decimal,
    pub time: DateTime<Utc>,
}

pub struct FeedBus {
    tx: broadcast::Sender<Tick>,
    latest: RwLock<HashMap<InstrumentKey, LatestPrice>>,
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
        latest.insert(
            tick.instrument.clone(),
            LatestPrice {
                price: tick.ltp,
                time: tick.time,
            },
        );
        // No consumers is not an error: the latest price is still kept.
        self.tx.send(tick).unwrap_or(0)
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
            .get(key)
            .copied()
    }

    /// The price that values a MARKET or SL-M order at `now`: during a
    /// session only one under [`FRESH_FOR`] old; outside one the last price
    /// of any age, since no ticks are expected then.
    pub fn price_at(
        &self,
        key: &InstrumentKey,
        now: DateTime<Utc>,
        in_session: bool,
    ) -> Option<Decimal> {
        let latest = self.latest(key)?;
        let fresh = now - latest.time < FRESH_FOR;
        (fresh || !in_session).then_some(latest.price)
    }
}

/// One consumer of the bus.
pub struct Subscriber {
    name: &'static str,
    rx: broadcast::Receiver<Tick>,
    dropped: u64,
}

impl Subscriber {
    /// The next tick, or `None` once the bus is gone. If this consumer fell
    /// behind, the ticks it missed are logged and skipped.
    pub async fn recv(&mut self) -> Option<Tick> {
        loop {
            match self.rx.recv().await {
                Ok(tick) => return Some(tick),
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

/// What the OMS asks to value MARKET and SL-M orders.
pub trait LastPrice: Send + Sync {
    /// A price fit to value an order now, or `None`.
    fn last_price(&self, key: &InstrumentKey) -> Option<Decimal>;
}

/// No prices: every MARKET and SL-M order is refused.
pub struct NoPrices;

impl LastPrice for NoPrices {
    fn last_price(&self, _: &InstrumentKey) -> Option<Decimal> {
        None
    }
}

/// The bus's prices for orders, judged by the wall clock and `in_session`.
pub struct OrderPrices {
    bus: Arc<FeedBus>,
    in_session: fn(DateTime<Utc>) -> bool,
}

impl OrderPrices {
    pub fn new(bus: Arc<FeedBus>, in_session: fn(DateTime<Utc>) -> bool) -> Self {
        Self { bus, in_session }
    }
}

impl LastPrice for OrderPrices {
    fn last_price(&self, key: &InstrumentKey) -> Option<Decimal> {
        let now = Utc::now();
        self.bus.price_at(key, now, (self.in_session)(now))
    }
}

fn ist() -> FixedOffset {
    FixedOffset::east_opt(5 * 3600 + 30 * 60).expect("+05:30 is a valid offset")
}

/// Regular NSE hours: Monday to Friday, 09:15 to 15:30 IST. Holidays and
/// special sessions are not known here; the market calendar (P-38)
/// replaces this once it is merged.
pub fn regular_hours(now: DateTime<Utc>) -> bool {
    let local = now.with_timezone(&ist());
    let open = NaiveTime::from_hms_opt(9, 15, 0).expect("valid time");
    let close = NaiveTime::from_hms_opt(15, 30, 0).expect("valid time");
    let weekday = !matches!(local.weekday(), Weekday::Sat | Weekday::Sun);
    weekday && (open..close).contains(&local.time())
}

#[cfg(test)]
mod tests {
    use super::*;
    use prism_core::Exchange;
    use rust_decimal_macros::dec;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().into()
    }

    fn infy() -> InstrumentKey {
        InstrumentKey::new(Exchange::Nse, "INFY")
    }

    fn tick(ltp: Decimal, time: &str) -> Tick {
        Tick {
            instrument: infy(),
            ltp,
            volume: None,
            time: at(time),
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
                time: at("2026-12-21T04:00:01Z")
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
    fn regular_hours_are_weekdays_09_15_to_15_30_ist() {
        // Monday 21 Dec 2026.
        assert!(!regular_hours(at("2026-12-21T03:44:59Z"))); // 09:14:59 IST
        assert!(regular_hours(at("2026-12-21T03:45:00Z"))); // 09:15
        assert!(regular_hours(at("2026-12-21T09:59:59Z"))); // 15:29:59
        assert!(!regular_hours(at("2026-12-21T10:00:00Z"))); // 15:30
        // Saturday 26 Dec 2026, 10:00 IST.
        assert!(!regular_hours(at("2026-12-26T04:30:00Z")));
    }
}
