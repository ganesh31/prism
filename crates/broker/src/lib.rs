//! The two broker-facing traits.
//!
//! Execution and market data are separate on purpose: on Indian brokers the
//! order APIs are free and data is a paid add-on, so one paid feed (say Dhan)
//! can drive strategies that send orders through another broker (say Kite).

use async_trait::async_trait;
use td_core::{InstrumentKey, Order, OrderId, OrderRequest, Position, Tick};
use tokio::sync::broadcast;

#[derive(Debug, thiserror::Error)]
pub enum BrokerError {
    #[error("not logged in or token expired")]
    Unauthorized,
    #[error("rejected by broker: {0}")]
    Rejected(String),
    #[error("no broker symbol mapping for {0}")]
    UnknownInstrument(InstrumentKey),
    #[error("rate limited, retry later")]
    RateLimited,
    #[error("network error: {0}")]
    Network(String),
    #[error("unexpected response: {0}")]
    Decode(String),
}

pub type BrokerResult<T> = Result<T, BrokerError>;

#[async_trait]
pub trait ExecutionBroker: Send + Sync {
    /// Short id used in config and logs, e.g. `"dhan"`.
    fn id(&self) -> &'static str;
    async fn place_order(&self, req: &OrderRequest) -> BrokerResult<OrderId>;
    async fn cancel_order(&self, id: &OrderId) -> BrokerResult<()>;
    async fn orders(&self) -> BrokerResult<Vec<Order>>;
    async fn positions(&self) -> BrokerResult<Vec<Position>>;
}

#[async_trait]
pub trait MarketData: Send + Sync {
    fn id(&self) -> &'static str;
    async fn subscribe(&self, instruments: &[InstrumentKey]) -> BrokerResult<()>;
    /// Every subscriber gets its own receiver on the same tick stream.
    fn ticks(&self) -> broadcast::Receiver<Tick>;
}

/// Maps the platform's `NSE:INFY` to what a broker expects
/// (a Dhan security id, a Kite trading symbol). Filled from the broker's
/// daily instrument master.
pub trait SymbolMap: Send + Sync {
    fn broker_symbol(&self, key: &InstrumentKey) -> Option<String>;
}

impl SymbolMap for std::collections::HashMap<InstrumentKey, String> {
    fn broker_symbol(&self, key: &InstrumentKey) -> Option<String> {
        self.get(key).cloned()
    }
}
