//! Every order goes through the OMS: risk checks first, then the broker.

mod paper;
mod risk;

pub use paper::PaperBroker;
pub use risk::{RiskError, RiskLimits};

use prism_broker::{BrokerError, ExecutionBroker};
use prism_core::{OrderId, OrderRequest};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, thiserror::Error)]
pub enum OmsError {
    #[error("kill switch is on: no new orders")]
    Halted,
    #[error(transparent)]
    Risk(#[from] RiskError),
    #[error(transparent)]
    Broker(#[from] BrokerError),
}

pub struct Oms {
    broker: Arc<dyn ExecutionBroker>,
    limits: RiskLimits,
    halted: AtomicBool,
}

impl Oms {
    pub fn new(broker: Arc<dyn ExecutionBroker>, limits: RiskLimits) -> Self {
        Self {
            broker,
            limits,
            halted: AtomicBool::new(false),
        }
    }

    pub fn broker(&self) -> &Arc<dyn ExecutionBroker> {
        &self.broker
    }

    /// `last_price` is used to value MARKET orders for the order-value limit.
    pub async fn submit(
        &self,
        req: &OrderRequest,
        last_price: Option<rust_decimal::Decimal>,
    ) -> Result<OrderId, OmsError> {
        if self.halted.load(Ordering::SeqCst) {
            return Err(OmsError::Halted);
        }
        self.limits.check(req, last_price)?;
        let id = self.broker.place_order(req).await?;
        tracing::info!(broker = self.broker.id(), order = %id, instrument = %req.instrument, "order placed");
        Ok(id)
    }

    /// Stops new orders. Open orders and positions are left to the trader.
    pub fn halt(&self) {
        self.halted.store(true, Ordering::SeqCst);
        tracing::warn!("kill switch engaged");
    }

    pub fn resume(&self) {
        self.halted.store(false, Ordering::SeqCst);
    }

    pub fn is_halted(&self) -> bool {
        self.halted.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prism_core::*;
    use rust_decimal_macros::dec;

    fn limit_buy(qty: u32, price: rust_decimal::Decimal) -> OrderRequest {
        OrderRequest {
            instrument: InstrumentKey::new(Exchange::Nse, "INFY"),
            side: Side::Buy,
            quantity: qty,
            order_type: OrderType::Limit,
            product: Product::Mis,
            price: Some(price),
            trigger_price: None,
            validity: Validity::Day,
            tag: None,
        }
    }

    #[tokio::test]
    async fn paper_fill_then_kill_switch() {
        let oms = Oms::new(Arc::new(PaperBroker::default()), RiskLimits::default());
        oms.submit(&limit_buy(10, dec!(1500)), None).await.unwrap();
        let pos = oms.broker().positions().await.unwrap();
        assert_eq!(pos[0].net_quantity, 10);
        assert_eq!(pos[0].average_price, dec!(1500));

        oms.halt();
        assert!(matches!(
            oms.submit(&limit_buy(1, dec!(1500)), None).await,
            Err(OmsError::Halted)
        ));
    }

    #[tokio::test]
    async fn order_value_limit_blocks_fat_finger() {
        let limits = RiskLimits {
            max_order_value: dec!(100000),
            ..RiskLimits::default()
        };
        let oms = Oms::new(Arc::new(PaperBroker::default()), limits);
        let err = oms
            .submit(&limit_buy(1000, dec!(1500)), None)
            .await
            .unwrap_err();
        assert!(matches!(err, OmsError::Risk(RiskError::OrderValue { .. })));
    }
}
