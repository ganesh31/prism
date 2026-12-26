//! What a widget shows until its own ticket builds it (P-24, P-25, P-31).

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::{
    AnyView, App, AppContext as _, Context, IntoElement, ParentElement as _, Render, Styled as _,
    Window, div,
};

use crate::kind::WidgetKind;

struct Placeholder {
    kind: WidgetKind,
}

pub fn content(kind: WidgetKind, cx: &mut App) -> AnyView {
    cx.new(|_| Placeholder { kind }).into()
}

impl Render for Placeholder {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .text_color(cx.theme().muted_foreground)
            .child(match self.kind {
                WidgetKind::Watchlist => "Your watchlist will be here",
                WidgetKind::Chart => "The chart will be here",
                WidgetKind::Orders => "Open orders will be here",
                WidgetKind::Positions => "Positions will be here",
                WidgetKind::Trades => "Today’s trades will be here",
            })
    }
}
