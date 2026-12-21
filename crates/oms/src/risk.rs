use prism_core::{OrderRequest, OrderType, SettingsSection};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// Stored as the `risk` settings row; missing fields take the defaults.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RiskLimits {
    /// Largest quantity in one order.
    pub max_quantity: u32,
    /// Largest value (quantity x price) of one order, in rupees.
    pub max_order_value: Decimal,
    /// Reject MARKET orders when no last price is known to value them.
    pub require_price_for_market: bool,
}

impl Default for RiskLimits {
    fn default() -> Self {
        Self {
            max_quantity: 5_000,
            max_order_value: Decimal::from(200_000),
            require_price_for_market: true,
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
    #[error("quantity {qty} is above the limit of {max}")]
    Quantity { qty: u32, max: u32 },
    #[error("order value ₹{value} is above the limit of ₹{max}")]
    OrderValue { value: Decimal, max: Decimal },
    #[error("no recent last price to value a MARKET or SL-M order")]
    NoPrice,
}

impl RiskLimits {
    pub fn check(&self, req: &OrderRequest, last_price: Option<Decimal>) -> Result<(), RiskError> {
        req.validate().map_err(RiskError::Invalid)?;
        if req.quantity > self.max_quantity {
            return Err(RiskError::Quantity {
                qty: req.quantity,
                max: self.max_quantity,
            });
        }
        let price = match req.order_type {
            OrderType::Limit | OrderType::StopLoss => req.price,
            // Valued at the last price only: an SL-M fills at market, so
            // its trigger price says nothing about the fill.
            OrderType::Market | OrderType::StopLossMarket => last_price,
        };
        match price {
            Some(p) => {
                let value = p * Decimal::from(req.quantity);
                if value > self.max_order_value {
                    return Err(RiskError::OrderValue {
                        value,
                        max: self.max_order_value,
                    });
                }
            }
            None if self.require_price_for_market => return Err(RiskError::NoPrice),
            None => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    #[test]
    fn stored_row_with_missing_fields_takes_defaults() {
        let partial: RiskLimits = serde_json::from_str(r#"{"max_quantity": 100}"#).unwrap();
        assert_eq!(partial.max_quantity, 100);
        assert_eq!(partial.max_order_value, dec!(200000));
        assert!(partial.require_price_for_market);
        let json = serde_json::to_string(&RiskLimits::default()).unwrap();
        assert_eq!(
            serde_json::from_str::<RiskLimits>(&json).unwrap(),
            RiskLimits::default()
        );
        assert_eq!(RiskLimits::KEY, "risk");
    }
}
