//! The limits on one order, and the settings they come from.
//!
//! The whole-lot check follows OpenAlgo's sandbox
//! (`sandbox/order_manager.py`, AGPL-3.0, (c) Rajandran R / marketcalls).
//! See NOTICE for the commit used.

use prism_core::{Exchange, OrderRequest, OrderType, SettingsSection};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// Stored as the `risk` settings row; missing fields take the defaults.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RiskLimits {
    /// Most shares in one order; also most units of a contract whose lot
    /// size is not known.
    pub max_quantity: u32,
    /// Most lots in one F&O order.
    pub max_lots: u32,
    /// Largest value (quantity x price) of one order, in rupees. Futures
    /// have their own.
    pub max_order_value: Decimal,
    /// Largest contract value of one futures order, in rupees.
    pub max_futures_value: Decimal,
}

impl Default for RiskLimits {
    fn default() -> Self {
        Self {
            max_quantity: 5_000,
            max_lots: 20,
            max_order_value: Decimal::from(200_000),
            max_futures_value: Decimal::from(2_000_000),
        }
    }
}

impl SettingsSection for RiskLimits {
    const KEY: &'static str = "risk";
}

#[derive(Debug, thiserror::Error)]
pub enum RiskError {
    #[error("invalid order: {0}")]
    Invalid(String),
    #[error("quantity {qty} is not a whole number of lots of {lot_size}")]
    PartLot { qty: u32, lot_size: u32 },
    #[error("quantity {qty} is above the limit of {max}")]
    Quantity { qty: u32, max: u32 },
    #[error("{lots} lots is above the limit of {max}")]
    Lots { lots: u32, max: u32 },
    #[error("order value ₹{value} is above the limit of ₹{max}")]
    OrderValue { value: Decimal, max: Decimal },
    #[error("futures order value ₹{value} is above the limit of ₹{max}")]
    FuturesValue { value: Decimal, max: Decimal },
    #[error("no recent last price to value a MARKET or SL-M order")]
    NoPrice,
}

/// The limit an order went over.
#[derive(Debug, Clone, PartialEq)]
pub struct Exceeded {
    /// Its field in [`RiskLimits`].
    pub limit: &'static str,
    pub value: Decimal,
    pub cap: Decimal,
}

impl RiskError {
    /// `None` if the order was refused for another reason than a limit.
    pub fn exceeded(&self) -> Option<Exceeded> {
        let (limit, value, cap) = match *self {
            Self::Quantity { qty, max } => ("max_quantity", qty.into(), max.into()),
            Self::Lots { lots, max } => ("max_lots", lots.into(), max.into()),
            Self::OrderValue { value, max } => ("max_order_value", value, max),
            Self::FuturesValue { value, max } => ("max_futures_value", value, max),
            Self::Invalid(_) | Self::PartLot { .. } | Self::NoPrice => return None,
        };
        Some(Exceeded { limit, value, cap })
    }
}

impl RiskLimits {
    /// Refuses a limit that would refuse every order.
    pub fn validate(&self) -> Result<(), String> {
        let limits = [
            ("max_quantity", self.max_quantity.into()),
            ("max_lots", self.max_lots.into()),
            ("max_order_value", self.max_order_value),
            ("max_futures_value", self.max_futures_value),
        ];
        match limits.iter().find(|(_, limit)| *limit <= Decimal::ZERO) {
            Some((name, _)) => Err(format!("{name} must be above zero")),
            None => Ok(()),
        }
    }

    /// `last_price` values MARKET and SL-M orders. `lot_size` is `None` for
    /// a contract the symbol master does not list.
    pub fn check(
        &self,
        req: &OrderRequest,
        last_price: Option<Decimal>,
        lot_size: Option<u32>,
    ) -> Result<(), RiskError> {
        req.validate().map_err(RiskError::Invalid)?;
        self.check_quantity(req, lot_size)?;
        let price = match req.order_type {
            OrderType::Limit | OrderType::StopLoss => req.price,
            // Valued at the last price only: an SL-M fills at market, so
            // its trigger price says nothing about the fill.
            OrderType::Market | OrderType::StopLossMarket => last_price,
        }
        .ok_or(RiskError::NoPrice)?;
        let value = price * Decimal::from(req.quantity);
        let future = is_fno(req) && req.instrument.symbol.ends_with("FUT");
        if future && value > self.max_futures_value {
            return Err(RiskError::FuturesValue {
                value,
                max: self.max_futures_value,
            });
        }
        if !future && value > self.max_order_value {
            return Err(RiskError::OrderValue {
                value,
                max: self.max_order_value,
            });
        }
        Ok(())
    }

    fn check_quantity(&self, req: &OrderRequest, lot_size: Option<u32>) -> Result<(), RiskError> {
        let qty = req.quantity;
        let lot_size = lot_size.filter(|&size| size > 0 && is_fno(req));
        let Some(lot_size) = lot_size else {
            if qty > self.max_quantity {
                let max = self.max_quantity;
                return Err(RiskError::Quantity { qty, max });
            }
            return Ok(());
        };
        if !qty.is_multiple_of(lot_size) {
            return Err(RiskError::PartLot { qty, lot_size });
        }
        let lots = qty / lot_size;
        if lots > self.max_lots {
            let max = self.max_lots;
            return Err(RiskError::Lots { lots, max });
        }
        Ok(())
    }
}

fn is_fno(req: &OrderRequest) -> bool {
    req.instrument.exchange == Exchange::Nfo
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::limit_buy;
    use prism_core::{Exchange, InstrumentKey};
    use rust_decimal_macros::dec;

    #[test]
    fn limits_must_be_above_zero() {
        let ok = RiskLimits::default();
        assert_eq!(ok.validate(), Ok(()));
        let bad = [
            (
                "max_quantity",
                RiskLimits {
                    max_quantity: 0,
                    ..ok.clone()
                },
            ),
            (
                "max_lots",
                RiskLimits {
                    max_lots: 0,
                    ..ok.clone()
                },
            ),
            (
                "max_order_value",
                RiskLimits {
                    max_order_value: dec!(-1),
                    ..ok.clone()
                },
            ),
            (
                "max_futures_value",
                RiskLimits {
                    max_futures_value: dec!(0),
                    ..ok
                },
            ),
        ];
        for (name, limits) in bad {
            let err = limits.validate().unwrap_err();
            assert!(err.contains(name), "{name}: {err}");
        }
    }

    const OPTION: &str = "NIFTY29DEC2624000CE";
    const FUTURE: &str = "NIFTY29DEC26FUT";

    fn fno_buy(symbol: &str, qty: u32, price: Decimal) -> OrderRequest {
        OrderRequest {
            instrument: InstrumentKey::new(Exchange::Nfo, symbol),
            ..limit_buy(qty, price)
        }
    }

    #[test]
    fn each_order_limit_at_below_and_above_its_cap() {
        let share = limit_buy;
        let option = |qty, price| fno_buy(OPTION, qty, price);
        let future = |qty, price| fno_buy(FUTURE, qty, price);
        let none = None::<(&str, Decimal, Decimal)>;
        let over = |limit, value, cap| Some((limit, value, cap));
        for (order, lot_size, expected) in [
            (share(4_999, dec!(10)), 1, none),
            (share(5_000, dec!(10)), 1, none),
            (
                share(5_001, dec!(10)),
                1,
                over("max_quantity", dec!(5001), dec!(5000)),
            ),
            (share(200, dec!(999.95)), 1, none),
            (share(200, dec!(1000)), 1, none),
            (
                share(200, dec!(1000.05)),
                1,
                over("max_order_value", dec!(200010), dec!(200000)),
            ),
            (option(1_235, dec!(10)), 65, none),
            (option(1_300, dec!(10)), 65, none),
            (
                option(1_365, dec!(10)),
                65,
                over("max_lots", dec!(21), dec!(20)),
            ),
            (
                option(1_300, dec!(200)),
                65,
                over("max_order_value", dec!(260000), dec!(200000)),
            ),
            (future(65, dec!(24000)), 65, none),
            (future(100, dec!(19999.95)), 100, none),
            (future(100, dec!(20000)), 100, none),
            (
                future(100, dec!(20000.05)),
                100,
                over("max_futures_value", dec!(2000005), dec!(2000000)),
            ),
        ] {
            let refused = RiskLimits::default().check(&order, None, Some(lot_size));
            let got = refused.err().map(|e| {
                let e = e.exceeded().expect("a limit");
                (e.limit, e.value, e.cap)
            });
            assert_eq!(got, expected, "{order:?}");
        }
    }

    #[test]
    fn a_part_lot_is_refused() {
        let limits = RiskLimits::default();
        for qty in [64, 66, 100] {
            let refused = limits.check(&fno_buy(OPTION, qty, dec!(10)), None, Some(65));
            let Err(e @ RiskError::PartLot { lot_size: 65, .. }) = refused else {
                panic!("{qty}: {refused:?}");
            };
            assert!(e.exceeded().is_none());
        }
        assert!(limits.check(&limit_buy(7, dec!(10)), None, Some(1)).is_ok());
    }

    #[test]
    fn an_unlisted_contract_counts_in_units() {
        let limits = RiskLimits::default();
        for lot_size in [None, Some(0)] {
            let check = |qty| limits.check(&fno_buy(OPTION, qty, dec!(10)), None, lot_size);
            assert!(check(5_000).is_ok());
            let over = check(5_001).unwrap_err().exceeded().unwrap();
            assert_eq!(over.limit, "max_quantity");
        }
    }

    #[test]
    fn market_and_slm_always_need_a_last_price() {
        let limits = RiskLimits::default();
        for order_type in [OrderType::Market, OrderType::StopLossMarket] {
            // The order's own prices never stand in for it.
            let mut order = limit_buy(10, dec!(1));
            order.order_type = order_type;
            order.trigger_price = Some(dec!(1500));
            assert!(matches!(
                limits.check(&order, None, None),
                Err(RiskError::NoPrice)
            ));
            assert!(limits.check(&order, Some(dec!(1500)), None).is_ok());
            assert!(matches!(
                limits.check(&order, Some(dec!(90000)), None),
                Err(RiskError::OrderValue { .. })
            ));
        }
    }

    #[test]
    fn stored_row_with_missing_fields_takes_defaults() {
        // A field of an older version is ignored.
        let partial: RiskLimits =
            serde_json::from_str(r#"{"max_quantity": 100, "require_price_for_market": false}"#)
                .unwrap();
        assert_eq!(partial.max_quantity, 100);
        assert_eq!(partial.max_order_value, dec!(200000));
        assert_eq!(partial.max_lots, 20);
        assert_eq!(partial.max_futures_value, dec!(2000000));
        let json = serde_json::to_string(&RiskLimits::default()).unwrap();
        assert_eq!(
            serde_json::from_str::<RiskLimits>(&json).unwrap(),
            RiskLimits::default()
        );
        assert_eq!(RiskLimits::KEY, "risk");
    }
}
