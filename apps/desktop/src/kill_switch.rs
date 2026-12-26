//! The kill switch (docs/SPEC.md, Risk limits and kill switch): the request
//! that turns it on or off, and the strip that every window shows while it
//! is on.

use std::time::Duration;

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, Hsla, InteractiveElement as _, IntoElement as _,
    ParentElement as _, StatefulInteractiveElement as _, Styled as _, black, div,
};
use reqwest::Method;
use serde_json::{Value, json};

use crate::bar::notify;
use crate::engine;
use crate::link::AskError;

const WAIT: Duration = Duration::from_secs(5);

/// Asks the engine to turn it on. If that fails, `window` says so.
///
/// Sent even if it seems to be so already: what the app shows may be old.
pub fn turn_on(window: AnyWindowHandle, cx: &mut App) {
    turn(true, json!({ "halt": true }), window, cx);
}

/// Asks the engine to turn it off. `halts` is the engine's number of the time
/// it was turned on that you saw: a later one stays, whichever request comes
/// first.
pub fn turn_off(halts: u64, window: AnyWindowHandle, cx: &mut App) {
    turn(false, json!({ "halt": false, "halts": halts }), window, cx);
}

fn turn(on: bool, body: Value, window: AnyWindowHandle, cx: &mut App) {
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
        // The window may be closed by now. Then any other says it.
        let others = cx.update(|cx| cx.windows());
        for window in std::iter::once(window).chain(others) {
            let said = said.clone();
            let told = window.update(cx, |_, window, cx| notify(window, cx, said));
            if told.is_ok() {
                return;
            }
        }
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
    let (red, text) = colors(cx);
    let strip = strip
        .flex_none()
        .w_full()
        .px_3()
        .py_1()
        .text_sm()
        .bg(red)
        .text_color(text)
        .aria_label(TEXT)
        .child(TEXT);
    Some(strip.into_any_element())
}

/// The strip's red and its text. The theme's own text for danger is made for
/// a faint red behind it, and can't be read on this one.
fn colors(cx: &App) -> (Hsla, Hsla) {
    (cx.theme().danger, black())
}

#[cfg(test)]
mod tests {
    use gpui_kit::component::{Theme, ThemeMode};
    use gpui_kit::{Rgba, TestAppContext};

    use super::*;

    fn luminance(color: Hsla) -> f32 {
        let color = Rgba::from(color);
        let part = |c: f32| {
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * part(color.r) + 0.7152 * part(color.g) + 0.0722 * part(color.b)
    }

    /// 4.5 is what WCAG AA asks of small text.
    #[gpui_kit::test]
    fn the_strip_can_be_read(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            for mode in [ThemeMode::Dark, ThemeMode::Light] {
                Theme::change(mode, None, cx);
                let (red, text) = colors(cx);
                let (a, b) = (luminance(red), luminance(text));
                let contrast = (a.max(b) + 0.05) / (a.min(b) + 0.05);
                assert!(contrast >= 4.5, "{mode:?}: {contrast}");
            }
        });
    }
}
