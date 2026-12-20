//! Nuvama (API Connect) plugin.
//!
//! Login flow and session values ported from OpenAlgo
//! (https://github.com/marketcalls/openalgo, AGPL-3.0),
//! broker/nuvama/api/auth_api.py and broker/nuvama/api/baseurl.py at commit
//! 701f303. Work in progress for P-07: the session type is here; the login
//! calls, the plugin and the engine's `/nuvama/callback` follow.

mod session;

pub use session::{NuvamaSession, expiry_time};

/// The plugin id.
pub const NUVAMA_ID: &str = "nuvama";
