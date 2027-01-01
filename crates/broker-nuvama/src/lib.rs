//! Nuvama (API Connect) plugin: the guided login, the session, live
//! ticks and candle history.
//!
//! Login flow, hosts and headers ported from OpenAlgo
//! (https://github.com/marketcalls/openalgo, AGPL-3.0, (c) Rajandran R /
//! marketcalls), broker/nuvama/api/auth_api.py, broker/nuvama/api/baseurl.py
//! and the Nuvama branch of blueprints/brlogin.py at commit 701f303; the
//! feed from broker/nuvama/streaming and the history from
//! broker/nuvama/api/data.py at the same commit. See NOTICE.

pub mod api;
mod groups;
mod history;
pub mod login;
mod plugin;
mod session;
mod stream;

pub use groups::{NIFTY_50, NIFTY_500};
pub use history::{HistoryRecorder, NuvamaHistory};
pub use login::{Answer, Credentials, LoginError, RequestId};
pub use plugin::{NuvamaPlugin, SessionId, read_response};
pub use session::{NuvamaSession, expiry_time};
pub use stream::{FeedStatus, NuvamaFeed, QuoteRecorder};

/// The plugin id, also the callback path segment (`/nuvama/callback`).
pub const NUVAMA_ID: &str = "nuvama";
