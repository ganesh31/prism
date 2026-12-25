//! The P&L of a broker's positions, before charges (docs/SPEC.md, P&L).

use prism_core::Position;
use rust_decimal::{Decimal, RoundingStrategy};

/// To the paisa: an average rarely divides evenly.
pub(crate) fn paise(amount: Decimal) -> Decimal {
    amount.round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero)
}

/// One position, with the broker that holds it and its P&L.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct PositionRow {
    pub broker: &'static str,
    /// Its `last_price` is the one it is valued at, its `realized_pnl` in
    /// whole paise.
    #[serde(flatten)]
    pub position: Position,
    /// From the average price; `None` while an open position has no price.
    pub unrealized_pnl: Option<Decimal>,
    /// Today's realised P&L plus the unrealised.
    pub pnl: Option<Decimal>,
}

impl PositionRow {
    /// `price` is the feed's; without one the position's own last price
    /// counts.
    pub fn new(broker: &'static str, mut position: Position, price: Option<Decimal>) -> Self {
        position.last_price = price.or(position.last_price);
        position.realized_pnl = paise(position.realized_pnl);
        let unrealized_pnl = if position.net_quantity == 0 {
            Some(Decimal::ZERO)
        } else {
            let per_unit = position.last_price.map(|p| p - position.average_price);
            per_unit.map(|p| paise(p * Decimal::from(position.net_quantity)))
        };
        Self {
            broker,
            unrealized_pnl,
            pnl: unrealized_pnl.map(|u| position.realized_pnl + u),
            position,
        }
    }
}

/// The day's P&L at one broker.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct DayPnl {
    pub realized_pnl: Decimal,
    pub unrealized_pnl: Decimal,
    pub pnl: Decimal,
    /// False while an open position has no price: it counts only what it
    /// realised.
    pub complete: bool,
}

impl DayPnl {
    pub fn of(rows: &[PositionRow]) -> Self {
        let realized_pnl: Decimal = rows.iter().map(|r| r.position.realized_pnl).sum();
        let unrealized_pnl: Decimal = rows.iter().filter_map(|r| r.unrealized_pnl).sum();
        Self {
            realized_pnl,
            unrealized_pnl,
            pnl: realized_pnl + unrealized_pnl,
            complete: rows.iter().all(|r| r.unrealized_pnl.is_some()),
        }
    }
}

/// One broker's positions and its day.
#[derive(Debug, Clone, PartialEq)]
pub struct Positions {
    pub broker: &'static str,
    pub rows: Vec<PositionRow>,
    pub total: DayPnl,
}

#[cfg(test)]
mod tests {
    use super::*;
    use prism_core::{Exchange, InstrumentKey, Position, Product};
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;

    fn position(net_quantity: i64, average_price: Decimal, realized_pnl: Decimal) -> Position {
        Position {
            instrument: InstrumentKey::new(Exchange::Nse, "INFY"),
            product: Product::Cnc,
            net_quantity,
            average_price,
            last_price: None,
            realized_pnl,
        }
    }

    fn row(position: Position, price: Option<Decimal>) -> PositionRow {
        PositionRow::new("paper", position, price)
    }

    #[test]
    fn a_long_and_a_short_are_valued_from_the_average() {
        let long = row(position(100, dec!(50), dec!(-1000)), Some(dec!(45)));
        assert_eq!(long.unrealized_pnl, Some(dec!(-500)));
        assert_eq!(long.pnl, Some(dec!(-1500)));
        let short = row(position(-100, dec!(50), dec!(0)), Some(dec!(45)));
        assert_eq!(short.unrealized_pnl, Some(dec!(500)));
        assert_eq!(short.pnl, Some(dec!(500)));
    }

    #[test]
    fn the_feeds_price_comes_before_the_positions_own() {
        let held = Position {
            last_price: Some(dec!(40)),
            ..position(100, dec!(50), dec!(0))
        };
        let live = row(held.clone(), Some(dec!(45)));
        assert_eq!(live.position.last_price, Some(dec!(45)));
        assert_eq!(live.pnl, Some(dec!(-500)));
        let saved = row(held, None);
        assert_eq!(saved.position.last_price, Some(dec!(40)));
        assert_eq!(saved.pnl, Some(dec!(-1000)));
    }

    #[test]
    fn without_a_price_the_pnl_is_unknown_and_the_total_says_so() {
        let priced = row(position(100, dec!(50), dec!(-1000)), Some(dec!(45)));
        let unpriced = row(position(100, dec!(3000), dec!(-250)), None);
        assert_eq!((unpriced.unrealized_pnl, unpriced.pnl), (None, None));
        let expected = DayPnl {
            realized_pnl: dec!(-1250),
            unrealized_pnl: dec!(-500),
            pnl: dec!(-1750),
            complete: false,
        };
        assert_eq!(DayPnl::of(&[priced, unpriced]), expected);
    }

    #[test]
    fn a_flat_position_needs_no_price() {
        let flat = row(position(0, dec!(0), dec!(-700)), None);
        assert_eq!(flat.unrealized_pnl, Some(dec!(0)));
        assert_eq!(flat.pnl, Some(dec!(-700)));
        let day = DayPnl::of(&[flat]);
        assert_eq!((day.pnl, day.complete), (dec!(-700), true));
    }

    #[test]
    fn pnl_is_in_whole_paise() {
        // Bought at 100, 100 and 101: the average does not divide evenly.
        let average = dec!(301) / dec!(3);
        let open = row(position(3, average, dec!(0)), Some(dec!(101)));
        assert_eq!(open.pnl, Some(dec!(2)));
        let realized = (dec!(101) - average) * dec!(3);
        let closed = row(position(0, dec!(0), realized), None);
        assert_eq!(closed.position.realized_pnl, dec!(2));
        assert_eq!(closed.pnl, Some(dec!(2)));
        assert_eq!(DayPnl::of(&[open, closed]).pnl, dec!(4));
        // Half a paisa rounds away from zero, for a loss too.
        let half = row(position(-1, dec!(100), dec!(-0.005)), Some(dec!(100.005)));
        assert_eq!(half.pnl, Some(dec!(-0.02)));
    }

    #[test]
    fn no_positions_is_a_complete_zero() {
        let day = DayPnl::of(&[]);
        assert_eq!((day.pnl, day.complete), (dec!(0), true));
    }
}
