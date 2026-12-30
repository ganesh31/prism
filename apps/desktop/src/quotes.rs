//! The last prices the engine sent, for every widget. They are apart from
//! the rest of the engine's news, so a price draws only what shows prices.

use std::collections::{HashMap, HashSet};

use gpui_kit::{App, AppContext as _, Context, Entity, Global};
use prism_core::{InstrumentKey, Tick};
use rust_decimal::{Decimal, RoundingStrategy};

use crate::link::Refused;

#[derive(Default)]
pub struct Quotes {
    last: HashMap<InstrumentKey, Tick>,
    /// Those whose last price is a replay's.
    replayed: HashSet<InstrumentKey>,
    refused: Refused,
}

struct TheQuotes(Entity<Quotes>);

impl Global for TheQuotes {}

pub fn register(cx: &mut App) {
    let quotes = cx.new(|_| Quotes::default());
    cx.set_global(TheQuotes(quotes));
}

pub fn the(cx: &App) -> Entity<Quotes> {
    cx.global::<TheQuotes>().0.clone()
}

impl Quotes {
    pub fn last(&self, symbol: &InstrumentKey) -> Option<&Tick> {
        self.last.get(symbol)
    }

    /// The code of the engine's reason to give no prices for a symbol.
    pub fn refused(&self, symbol: &InstrumentKey) -> Option<&str> {
        self.refused.get(symbol).map(String::as_str)
    }

    pub fn set(&mut self, tick: Tick, replay: bool, cx: &mut Context<Self>) {
        let symbol = tick.instrument.clone();
        match replay {
            true => self.replayed.insert(symbol.clone()),
            false => self.replayed.remove(&symbol),
        };
        self.last.insert(symbol, tick);
        cx.notify();
    }

    /// Forgets replayed prices but those of `replay`, the symbol being
    /// replayed now. The engine sends the live price after a replay only if
    /// it has one, and an old price must not pass for it.
    pub fn end_replays(&mut self, replay: Option<&InstrumentKey>, cx: &mut Context<Self>) {
        let ended = |symbol: &InstrumentKey| Some(symbol) != replay;
        for symbol in self.replayed.extract_if(ended) {
            self.last.remove(&symbol);
            cx.notify();
        }
    }

    pub fn set_refused(&mut self, refused: Refused, cx: &mut Context<Self>) {
        self.refused = refused;
        cx.notify();
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        *self = Self::default();
        cx.notify();
    }
}

fn rounded(number: Decimal) -> Decimal {
    number.round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero)
}

pub fn price(price: Decimal) -> String {
    format!("{:.2}", rounded(price))
}

/// The change since the day before: its sign, and it and its % as text.
#[derive(Debug, PartialEq)]
pub struct Change {
    pub up: Option<bool>,
    pub points: String,
    pub percent: String,
}

/// `None` when the previous close is not known.
pub fn change(tick: &Tick) -> Option<Change> {
    let close = tick.previous_close.filter(|close| !close.is_zero())?;
    let points = tick.ltp - close;
    let signed = |number: Decimal| {
        let number = rounded(number);
        match number.is_zero() {
            true => "0.00".to_owned(),
            false => format!("{number:+.2}"),
        }
    };
    Some(Change {
        up: (!points.is_zero()).then_some(points > Decimal::ZERO),
        points: signed(points),
        percent: format!("{}%", signed(points / close * Decimal::ONE_HUNDRED)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tick(ltp: &str, close: Option<&str>) -> Tick {
        let number = |s: &str| s.parse::<Decimal>().unwrap();
        serde_json::from_value(serde_json::json!({
            "instrument": { "exchange": "NSE", "symbol": "INFY" },
            "ltp": number(ltp),
            "volume": null,
            "time": "2026-12-30T04:00:00Z",
            "previous_close": close.map(number),
        }))
        .unwrap()
    }

    #[test]
    fn a_change_is_from_the_close_before() {
        let of = |ltp, close| {
            let change = change(&tick(ltp, close))?;
            Some((change.up, change.points, change.percent))
        };
        let is = |up, points: &str, percent: &str| Some((up, points.into(), percent.into()));
        // INFY as Nuvama sent it, with its own `chg` and `chgp`.
        assert_eq!(
            of("1098.40", Some("1088.50")),
            is(Some(true), "+9.90", "+0.91%")
        );
        assert_eq!(
            of("1094.50", Some("1106.00")),
            is(Some(false), "-11.50", "-1.04%")
        );
        assert_eq!(
            of("50000.10", Some("50000")),
            is(Some(true), "+0.10", "0.00%")
        );
        assert_eq!(of("7", Some("7.00")), is(None, "0.00", "0.00%"));
        assert_eq!(of("7", None), None);
        assert_eq!(of("7", Some("0")), None);
    }

    #[test]
    fn a_price_has_two_decimals() {
        let price = |p: &str| price(p.parse().unwrap());
        assert_eq!(price("1512"), "1512.00");
        assert_eq!(price("0.005"), "0.01");
    }
}
