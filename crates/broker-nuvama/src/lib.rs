//! Nuvama (API Connect) plugin: the guided login, the session and live
//! ticks. History follows in P-09.
//!
//! Login flow, hosts and headers ported from OpenAlgo
//! (https://github.com/marketcalls/openalgo, AGPL-3.0, (c) Rajandran R /
//! marketcalls), broker/nuvama/api/auth_api.py, broker/nuvama/api/baseurl.py
//! and the Nuvama branch of blueprints/brlogin.py at commit 701f303; the
//! feed from broker/nuvama/streaming at the same commit. See NOTICE.

pub mod api;
pub mod login;
mod plugin;
mod session;
mod stream;

pub use login::{Answer, Credentials, LoginError, RequestId};
pub use plugin::{NuvamaPlugin, SessionId, read_response};
pub use session::{NuvamaSession, expiry_time};
pub use stream::{FeedStatus, NuvamaFeed, QuoteRecorder};

/// The plugin id, also the callback path segment (`/nuvama/callback`).
pub const NUVAMA_ID: &str = "nuvama";
