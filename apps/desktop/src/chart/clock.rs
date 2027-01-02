//! The time, which a test can set.

use chrono::{DateTime, Utc};
use gpui_kit::App;

/// Runs on with the test's own clock.
#[cfg(test)]
pub struct TestClock {
    pub at: DateTime<Utc>,
    pub since: std::time::Instant,
}

#[cfg(test)]
impl gpui_kit::Global for TestClock {}

pub fn now(cx: &App) -> DateTime<Utc> {
    #[cfg(test)]
    if let Some(clock) = cx.try_global::<TestClock>() {
        return clock.at + (cx.background_executor().now() - clock.since);
    }
    let _ = cx;
    Utc::now()
}
