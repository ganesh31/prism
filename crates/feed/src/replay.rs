//! Replay (docs/SPEC.md, Feed bus, candles and replay, Replay mode): one
//! session's 1m candles played back as ticks. The clock, the bus and the
//! paper broker of a replay are the engine's.

use chrono::Duration;
use prism_core::{Candle, InstrumentKey, Tick};
use rust_decimal::Decimal;

/// Ticks each 1m candle becomes.
pub const TICKS_PER_CANDLE: usize = 4;

/// Between ticks at 1×.
pub const TICK_GAP: Duration = Duration::seconds(15);

/// The prices of a candle in the order they are played: the low before the
/// high in a rising candle, the high first in a falling one.
fn path(c: &Candle) -> [Decimal; TICKS_PER_CANDLE] {
    if c.close >= c.open {
        [c.open, c.low, c.high, c.close]
    } else {
        [c.open, c.high, c.low, c.close]
    }
}

/// One session being played, a tick at a time.
#[derive(Debug, Clone)]
pub struct Playback {
    instrument: InstrumentKey,
    minutes: Vec<Candle>,
    /// Ticks played so far.
    played: usize,
    /// The day's volume up to the last tick: ticks carry a running total.
    total: u64,
}

impl Playback {
    /// Plays `minutes`, 1m candles of one session, oldest first.
    pub fn new(instrument: InstrumentKey, minutes: Vec<Candle>) -> Self {
        Self {
            instrument,
            minutes,
            played: 0,
            total: 0,
        }
    }

    /// The next tick, or `None` when the session has been played. A
    /// candle's volume comes with its close.
    pub fn next_tick(&mut self) -> Option<Tick> {
        let candle = self.minutes.get(self.played / TICKS_PER_CANDLE)?;
        let part = self.played % TICKS_PER_CANDLE;
        if part == TICKS_PER_CANDLE - 1 {
            self.total += candle.volume;
        }
        self.played += 1;
        Some(Tick {
            instrument: self.instrument.clone(),
            ltp: path(candle)[part],
            volume: Some(self.total),
            time: candle.time + TICK_GAP * i32::try_from(part).expect("a candle has four ticks"),
            previous_close: None,
        })
    }

    /// The ticks up to the next close: the rest of a candle already begun,
    /// else a whole one. Empty when the session has been played.
    pub fn step(&mut self) -> Vec<Tick> {
        let left = TICKS_PER_CANDLE - self.played % TICKS_PER_CANDLE;
        (0..left).map_while(|_| self.next_tick()).collect()
    }

    pub fn is_finished(&self) -> bool {
        self.played == self.candles() * TICKS_PER_CANDLE
    }

    /// Candles in the session.
    pub fn candles(&self) -> usize {
        self.minutes.len()
    }

    /// Candles played to their close.
    pub fn candles_played(&self) -> usize {
        self.played / TICKS_PER_CANDLE
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CandleBuilder, MarketHours};
    use prism_calendar::Calendar;
    use prism_core::Exchange;
    use rust_decimal_macros::dec;
    use std::sync::Arc;

    fn infy() -> InstrumentKey {
        InstrumentKey::new(Exchange::Nse, "INFY")
    }

    fn candle(time: &str, [open, high, low, close]: [Decimal; 4], volume: u64) -> Candle {
        Candle {
            time: time.parse().unwrap(),
            open,
            high,
            low,
            close,
            volume,
        }
    }

    /// Two candles of 23 Dec 2026, a minute missing between them.
    fn two() -> Playback {
        let rising = [dec!(100), dec!(104), dec!(99), dec!(103)];
        let falling = [dec!(103), dec!(105), dec!(98), dec!(101)];
        Playback::new(
            infy(),
            vec![
                candle("2026-12-23T03:45:00Z", rising, 70),
                candle("2026-12-23T03:47:00Z", falling, 30),
            ],
        )
    }

    #[test]
    fn a_candle_is_four_ticks_with_its_volume_on_the_close() {
        let mut p = two();
        let ticks: Vec<_> = std::iter::from_fn(|| p.next_tick())
            .map(|t| (t.time.format("%H:%M:%S").to_string(), t.ltp, t.volume))
            .collect();
        let tick = |at: &str, ltp, volume| (at.to_owned(), ltp, Some(volume));
        assert_eq!(
            ticks,
            [
                tick("03:45:00", dec!(100), 0),
                tick("03:45:15", dec!(99), 0),
                tick("03:45:30", dec!(104), 0),
                tick("03:45:45", dec!(103), 70),
                tick("03:47:00", dec!(103), 70),
                tick("03:47:15", dec!(105), 70),
                tick("03:47:30", dec!(98), 70),
                tick("03:47:45", dec!(101), 100),
            ]
        );
        assert!(p.is_finished());
        // An unchanged close counts as rising.
        let flat = candle(
            "2026-12-23T03:45:00Z",
            [dec!(5), dec!(7), dec!(4), dec!(5)],
            1,
        );
        assert_eq!(path(&flat), [dec!(5), dec!(4), dec!(7), dec!(5)]);
    }

    #[test]
    fn a_step_ends_at_a_close() {
        let mut p = two();
        p.next_tick();
        // The rest of the first candle, then the whole second.
        assert_eq!(p.step().len(), 3);
        assert_eq!((p.candles_played(), p.is_finished()), (1, false));
        assert_eq!(p.step().last().unwrap().ltp, dec!(101));
        assert!(p.is_finished());
        assert_eq!(p.step(), []);
    }

    #[test]
    fn a_replayed_session_reproduces_its_candles() {
        // The real minutes recorded in testdata/nuvama/ticks.jsonl, and the
        // hole its feed break left.
        let minutes = vec![
            candle(
                "2026-12-24T05:42:00Z",
                [dec!(1094.5), dec!(1094.8), dec!(1094.2), dec!(1094.8)],
                3964,
            ),
            candle(
                "2026-12-24T05:43:00Z",
                [dec!(1094.8), dec!(1095.7), dec!(1094.5), dec!(1095.4)],
                5199,
            ),
            candle(
                "2026-12-24T05:46:00Z",
                [dec!(1095.4), dec!(1095.5), dec!(1094.9), dec!(1094.9)],
                23035,
            ),
        ];
        let mut p = Playback::new(infy(), minutes.clone());
        let mut b = CandleBuilder::new(Arc::new(MarketHours::new(Calendar::nse())));
        let mut built = Vec::new();
        while let Some(t) = p.next_tick() {
            built.extend(b.push(&t, t.time));
        }
        built.extend(b.current(&infy()));
        assert_eq!(built, minutes);
    }
}
