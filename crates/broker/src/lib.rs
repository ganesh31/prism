//! Broker plugins and the traits they implement.
//!
//! Execution, market data and history are separate traits: in the MVP
//! Nuvama supplies the data while the active broker (the Dhan sandbox) or
//! paper takes the orders (docs/adr/0005). Each broker crate exposes a
//! [`BrokerPlugin`] that says which of these it offers.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use prism_core::{
    BrokerOrder, BrokerOrderId, Candle, InstrumentKey, NotTradable, OrderRequest, OrderTag,
    OrderUpdate, Position, Tick, Timeframe,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use tokio::sync::broadcast;

mod pending;
pub use pending::{
    CallbackRefused, ConfirmRefused, LoginAttempt, LoginProgress, PENDING_LOGIN_TTL, PendingLogins,
};

#[derive(Debug, thiserror::Error)]
pub enum BrokerError {
    #[error("not logged in or token expired")]
    Unauthorized,
    #[error("rejected by broker: {0}")]
    Rejected(String),
    #[error("no broker symbol mapping for {0}")]
    UnknownInstrument(InstrumentKey),
    #[error("{0} is not taking orders: its session is over until 09:00 on the next trading day")]
    MarketClosed(InstrumentKey),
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
    /// The plugin id, e.g. `"dhan_sandbox"`.
    fn id(&self) -> &'static str;

    /// Places an order carrying Prism's tag. Placing the same tag twice must
    /// not create a second order: after a network error the adapter looks
    /// the order up by its tag before retrying, and answers `Network` when
    /// it cannot tell whether the order exists.
    async fn place_order(&self, tag: &OrderTag, req: &OrderRequest) -> BrokerResult<BrokerOrderId>;

    /// The order this broker holds under `tag`, if it can say without a
    /// network call: a repeated request then gets it before any check that
    /// is for new orders only.
    async fn find_tag(&self, _tag: &OrderTag) -> BrokerResult<Option<BrokerOrderId>> {
        Ok(None)
    }

    /// Changes an open order to `updated` (new price, trigger price or
    /// quantity); the broker keeps the same order.
    async fn modify_order(&self, id: &BrokerOrderId, updated: &OrderRequest) -> BrokerResult<()>;

    async fn cancel_order(&self, id: &BrokerOrderId) -> BrokerResult<()>;

    /// The broker's own order book for today: the record (docs/adr/0004),
    /// including orders placed outside Prism.
    async fn orders(&self) -> BrokerResult<Vec<BrokerOrder>>;

    async fn positions(&self) -> BrokerResult<Vec<Position>>;

    /// Every order change, pushed or found by polling. Each call gets its
    /// own receiver on the same stream.
    fn order_updates(&self) -> broadcast::Receiver<OrderUpdate>;
}

#[async_trait]
pub trait MarketData: Send + Sync {
    fn id(&self) -> &'static str;
    async fn subscribe(&self, instruments: &[InstrumentKey]) -> BrokerResult<()>;
    /// Every subscriber gets its own receiver on the same tick stream.
    fn ticks(&self) -> broadcast::Receiver<Tick>;
}

/// What one history request brought back.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CandlePage {
    /// Oldest first.
    pub candles: Vec<Candle>,
    /// Every bar the broker has from here up to the request's `to` is in
    /// `candles` (or before its `from`): the `to` that asks for the next
    /// older page. `None` when the broker has nothing older.
    pub older: Option<DateTime<Utc>>,
    /// Bars in the range that came but could not be read. With any, `older`
    /// does not hold: the page has holes and must be asked for again.
    pub unreadable: usize,
}

#[async_trait]
pub trait HistorySource: Send + Sync {
    fn id(&self) -> &'static str;
    /// `Unauthorized` without a current login, as `fetch_candles` would
    /// answer. Asks no one.
    fn ready(&self) -> BrokerResult<()>;
    /// One bounded request for candles with bar starts in `[from, to)`,
    /// newest first: a range too long for one request gives its newest
    /// part. A daily bar starts at 00:00 UTC of its IST date.
    /// Paging, pacing and back-off belong to the caller, not the plugin.
    async fn fetch_candles(
        &self,
        instrument: &InstrumentKey,
        timeframe: Timeframe,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> BrokerResult<CandlePage>;
}

/// Maps the platform's `NSE:INFY` to what a broker expects (for example a
/// Dhan security id). Filled from the symbol master.
pub trait SymbolMap: Send + Sync {
    fn broker_symbol(&self, key: &InstrumentKey) -> Option<String>;
}

impl SymbolMap for std::collections::HashMap<InstrumentKey, String> {
    fn broker_symbol(&self, key: &InstrumentKey) -> Option<String> {
        self.get(key).cloned()
    }
}

/// Whether an instrument may be ordered now: known to the symbol master,
/// not data only, not past expiry. Checked before any broker sees the order.
pub trait Tradability: Send + Sync {
    fn tradable(&self, key: &InstrumentKey) -> Result<(), NotTradable>;

    /// The contract's lot size, also past its expiry; `None` if the symbol
    /// master does not list it.
    fn lot_size(&self, key: &InstrumentKey) -> Option<u32>;
}

/// What a broker plugin can do. Only a broker with `orders` can be the
/// active broker.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub live_data: bool,
    pub history: bool,
    pub orders: bool,
    /// Orders go to a test environment, never a live account.
    pub sandbox: bool,
    /// The broker pushes order updates itself; without it, it is polled.
    pub order_updates: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionStatus {
    LoggedIn,
    Expired,
    NotSetUp,
}

/// A session status shared between a plugin and its adapters, so an
/// adapter that sees a 401 can mark the plugin `Expired`.
#[derive(Debug, Clone)]
pub struct SessionFlag(Arc<AtomicU8>);

impl SessionFlag {
    pub fn new(status: SessionStatus) -> Self {
        Self(Arc::new(AtomicU8::new(Self::encode(status))))
    }

    pub fn get(&self) -> SessionStatus {
        match self.0.load(Ordering::SeqCst) {
            0 => SessionStatus::LoggedIn,
            1 => SessionStatus::Expired,
            _ => SessionStatus::NotSetUp,
        }
    }

    pub fn set(&self, status: SessionStatus) {
        self.0.store(Self::encode(status), Ordering::SeqCst);
    }

    fn encode(status: SessionStatus) -> u8 {
        match status {
            SessionStatus::LoggedIn => 0,
            SessionStatus::Expired => 1,
            SessionStatus::NotSetUp => 2,
        }
    }
}

/// One broker's integration: what it can do, whether you are logged in, and
/// the adapters it provides.
pub trait BrokerPlugin: Send + Sync {
    fn id(&self) -> &'static str;
    fn display_name(&self) -> &'static str;
    fn capabilities(&self) -> Capabilities;
    fn session_status(&self) -> SessionStatus;

    fn market_data(&self) -> Option<Arc<dyn MarketData>> {
        None
    }
    fn history(&self) -> Option<Arc<dyn HistorySource>> {
        None
    }
    fn execution(&self) -> Option<Arc<dyn ExecutionBroker>> {
        None
    }
}

/// The broker plugins the engine knows about, in display order. The engine
/// builds it from each broker crate's plugin.
#[derive(Default, Clone)]
pub struct Registry {
    plugins: Vec<Arc<dyn BrokerPlugin>>,
}

impl Registry {
    pub fn new(plugins: Vec<Arc<dyn BrokerPlugin>>) -> Self {
        Self { plugins }
    }

    pub fn get(&self, id: &str) -> Option<&Arc<dyn BrokerPlugin>> {
        self.plugins.iter().find(|p| p.id() == id)
    }

    pub fn all(&self) -> &[Arc<dyn BrokerPlugin>] {
        &self.plugins
    }

    /// Plugins whose capabilities pass `needs`, e.g. `|c| c.orders`.
    pub fn with(&self, needs: impl Fn(&Capabilities) -> bool) -> Vec<Arc<dyn BrokerPlugin>> {
        self.plugins
            .iter()
            .filter(|p| needs(&p.capabilities()))
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        id: &'static str,
        caps: Capabilities,
        session: SessionFlag,
    }

    impl BrokerPlugin for Fake {
        fn id(&self) -> &'static str {
            self.id
        }
        fn display_name(&self) -> &'static str {
            self.id
        }
        fn capabilities(&self) -> Capabilities {
            self.caps
        }
        fn session_status(&self) -> SessionStatus {
            self.session.get()
        }
    }

    fn registry() -> Registry {
        let data = Capabilities {
            live_data: true,
            history: true,
            ..Capabilities::default()
        };
        let orders = Capabilities {
            orders: true,
            sandbox: true,
            ..Capabilities::default()
        };
        Registry::new(vec![
            Arc::new(Fake {
                id: "data",
                caps: data,
                session: SessionFlag::new(SessionStatus::LoggedIn),
            }),
            Arc::new(Fake {
                id: "orders",
                caps: orders,
                session: SessionFlag::new(SessionStatus::NotSetUp),
            }),
        ])
    }

    #[test]
    fn filters_by_capability() {
        let r = registry();
        let ids = |v: Vec<Arc<dyn BrokerPlugin>>| v.iter().map(|p| p.id()).collect::<Vec<_>>();
        assert_eq!(ids(r.with(|c| c.orders)), ["orders"]);
        assert_eq!(ids(r.with(|c| c.live_data)), ["data"]);
        assert!(r.with(|c| c.live_data && c.orders).is_empty());
        assert!(r.get("orders").is_some());
        assert!(r.get("kite").is_none());
    }

    #[test]
    fn session_flag_is_shared() {
        let flag = SessionFlag::new(SessionStatus::LoggedIn);
        let adapter_copy = flag.clone();
        adapter_copy.set(SessionStatus::Expired);
        assert_eq!(flag.get(), SessionStatus::Expired);
        flag.set(SessionStatus::NotSetUp);
        assert_eq!(adapter_copy.get(), SessionStatus::NotSetUp);
    }
}
