//! The P&L of the day at one broker, for the daily loss limit.
//!
//! As in OpenAlgo (`services/strategy_module/engine.py`, AGPL-3.0, (c)
//! Rajandran R / marketcalls), realised and unrealised P&L are added up and
//! compared at every tick. See NOTICE for the commit used.

use prism_core::{InstrumentKey, Position};
use rust_decimal::Decimal;

/// Realised P&L, plus each open quantity valued against its average price.
/// A position with no price yet counts only what it realised.
pub fn day_pnl(
    positions: &[Position],
    price: impl Fn(&InstrumentKey) -> Option<Decimal>,
) -> Decimal {
    let pnl = |p: &Position| {
        let unrealised = price(&p.instrument)
            .map(|price| (price - p.average_price) * Decimal::from(p.net_quantity));
        p.realized_pnl + unrealised.unwrap_or_default()
    };
    positions.iter().map(pnl).sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paper::testing::paper;
    use crate::{Oms, RiskLimits};
    use prism_core::{Exchange, Product};
    use rust_decimal_macros::dec;

    fn position(symbol: &str, net_quantity: i64, average: Decimal, realized: Decimal) -> Position {
        Position {
            instrument: InstrumentKey::new(Exchange::Nse, symbol),
            product: Product::Cnc,
            net_quantity,
            average_price: average,
            realized_pnl: realized,
        }
    }

    /// Prices INFY at 45 and nothing else.
    fn infy_at_45(key: &InstrumentKey) -> Option<Decimal> {
        (key.symbol == "INFY").then_some(dec!(45))
    }

    #[test]
    fn day_pnl_is_realised_plus_unrealised() {
        let long = position("INFY", 100, dec!(50), dec!(-1000));
        let short = position("INFY", -100, dec!(50), dec!(0));
        assert_eq!(
            day_pnl(std::slice::from_ref(&long), infy_at_45),
            dec!(-1500)
        );
        assert_eq!(day_pnl(std::slice::from_ref(&short), infy_at_45), dec!(500));
        assert_eq!(day_pnl(&[long, short], infy_at_45), dec!(-1000));
        assert_eq!(day_pnl(&[], infy_at_45), dec!(0));
    }

    #[test]
    fn a_position_without_a_price_counts_only_what_it_realised() {
        let held = position("TCS", 100, dec!(3000), dec!(-250));
        assert_eq!(day_pnl(&[held], infy_at_45), dec!(-250));
    }

    #[test]
    fn a_flat_position_counts_what_it_realised() {
        let flat = position("INFY", 0, dec!(0), dec!(-700));
        assert_eq!(day_pnl(&[flat], infy_at_45), dec!(-700));
    }

    fn oms(max_daily_loss: Decimal) -> Oms {
        let limits = RiskLimits {
            max_daily_loss,
            ..RiskLimits::default()
        };
        Oms::new(paper(), limits)
    }

    #[test]
    fn the_switch_turns_on_at_the_limit() {
        for (pnl, on) in [
            (dec!(-4999.95), false),
            (dec!(-5000), true),
            (dec!(-5000.05), true),
            (dec!(6000), false),
        ] {
            let oms = oms(dec!(5000));
            assert_eq!(oms.check_loss("paper", pnl), on, "{pnl}");
            assert_eq!(oms.is_halted(), on, "{pnl}");
        }
    }

    #[test]
    fn an_unrealised_loss_alone_turns_it_on() {
        let oms = oms(dec!(5000));
        let held = position("INFY", 1_000, dec!(50), dec!(0));
        assert!(oms.check_loss("paper", day_pnl(&[held], infy_at_45)));
    }

    #[test]
    fn turned_off_while_still_over_it_turns_on_again() {
        let oms = oms(dec!(5000));
        assert!(oms.check_loss("paper", dec!(-5000)));
        // On already.
        assert!(!oms.check_loss("paper", dec!(-6000)));
        oms.resume();
        assert!(oms.check_loss("paper", dec!(-5000)));
        assert!(oms.is_halted());
    }

    #[test]
    fn a_limit_of_zero_allows_a_flat_day() {
        let oms = oms(dec!(0));
        assert!(!oms.check_loss("paper", dec!(0)));
        assert!(oms.check_loss("paper", dec!(-0.05)));
    }
}
