//! A window that shows one popped-out widget.

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Context, Entity, IntoElement, ParentElement as _,
    Render, Result, Styled as _, Subscription, Task, Window, WindowOptions, div, px, size,
};

use crate::layout::Frame;
use crate::place;
use crate::widget::Widget;
use crate::workspace::Workspace;

struct PopOut {
    widget: Entity<Widget>,
    _moved: Subscription,
}

/// Opens the window. Closing it puts the widget back in the workspace.
pub fn open(
    workspace: Entity<Workspace>,
    widget: Entity<Widget>,
    frame: &Frame,
    cx: &mut App,
) -> Task<Result<AnyWindowHandle>> {
    let title = format!("{} · Prism", widget.read(cx).kind().title());
    let options = WindowOptions {
        window_min_size: Some(size(px(240.), px(160.))),
        ..place::options(&title, frame, cx)
    };
    let workspace = workspace.downgrade();
    let opening = gpui_kit::open_window(options, cx, move |window, cx| {
        let closing = widget.downgrade();
        window.on_window_should_close(cx, move |_, cx| {
            if let Some(widget) = closing.upgrade() {
                workspace
                    .update(cx, |workspace, cx| workspace.put_back(&widget, cx))
                    .ok();
            }
            true
        });
        cx.new(|cx| PopOut::new(widget, window, cx))
    });
    cx.spawn(async move |_| Ok(opening.await?.0))
}

impl PopOut {
    fn new(widget: Entity<Widget>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let moved = cx.observe_window_bounds(window, |this, window, cx| {
            this.widget.update(cx, |widget, cx| {
                // Not once it is back in the dock and this window is closing.
                if let Some(before) = widget.window() {
                    let frame = place::of(window, Some(before), cx);
                    widget.set_window(Some(frame), cx);
                }
            });
        });
        Self {
            widget,
            _moved: moved,
        }
    }
}

impl Render for PopOut {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(self.widget.clone())
    }
}
