//! The kill switch (docs/SPEC.md, Risk limits and kill switch): the request
//! that turns it on or off, and the strip that every window shows while it
//! is on.

use std::time::Duration;

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, InteractiveElement as _, IntoElement as _,
    ParentElement as _, StatefulInteractiveElement as _, Styled as _, div,
};
use reqwest::Method;
use serde_json::json;

use crate::bar::notify;
use crate::engine;
use crate::link::AskError;

const WAIT: Duration = Duration::from_secs(5);

/// Asks the engine to turn it on or off. If that fails, `window` says so.
///
/// Sent even if it seems to be so already: what the app shows may be old.
pub fn turn(on: bool, window: AnyWindowHandle, cx: &mut App) {
    let body = json!({ "halt": on });
    let engine = engine::the(cx).read(cx);
    let answered = engine.ask(Method::POST, "/api/v1/killswitch", Some(body), WAIT);
    cx.spawn(async move |cx| {
        let word = if on { "on" } else { "off" };
        let cannot = |why: &str| format!("The kill switch can't be turned {word}: {why}");
        let said = match answered.await {
            Ok(reply) if reply.status == 200 => return,
            Ok(reply) => cannot(
                reply.body["message"]
                    .as_str()
                    .unwrap_or("the engine refused"),
            ),
            Err(AskError::NotConnected) => cannot("the engine is not connected"),
            Err(AskError::NoAnswer) => {
                let still = if on {
                    "may not be on"
                } else {
                    "may still be on"
                };
                format!("No answer from the engine: the kill switch {still}")
            }
        };
        window
            .update(cx, |_, window, cx| notify(window, cx, said))
            .ok();
    })
    .detach();
}

/// What every window shows at its top while the switch is on.
pub fn strip(cx: &App) -> Option<AnyElement> {
    const TEXT: &str = "Kill switch on: new orders and changes are blocked, cancels still work";
    let halted = engine::the(cx)
        .read(cx)
        .state()
        .is_some_and(|state| state.halted);
    let strip = halted.then(|| div().id("kill-switch-strip"))?;
    #[cfg(test)]
    let strip = gpui_kit::TestSupportExt::test_support(strip);
    let theme = cx.theme();
    let strip = strip
        .flex_none()
        .w_full()
        .px_3()
        .py_1()
        .text_sm()
        .bg(theme.danger)
        .text_color(theme.danger_foreground)
        .aria_label(TEXT)
        .child(TEXT);
    Some(strip.into_any_element())
}
