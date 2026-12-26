//! What a widget shows until its own ticket builds it (P-24, P-25, P-31).

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyView, App, AppContext as _, Context, IntoElement, ParentElement as _, Render, Styled as _,
    WeakEntity, Window, div,
};
use prism_core::{Exchange, InstrumentKey};

use crate::kind::WidgetKind;
use crate::widget::Widget;

/// Symbols to try linking with, until watchlists are real (P-24).
const SAMPLES: [&str; 5] = ["INFY", "TCS", "HDFCBANK", "RELIANCE", "SBIN"];

struct Placeholder {
    kind: WidgetKind,
    widget: WeakEntity<Widget>,
}

pub fn content(kind: WidgetKind, widget: WeakEntity<Widget>, cx: &mut App) -> AnyView {
    cx.new(|_| Placeholder { kind, widget }).into()
}

impl Render for Placeholder {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let shown = div().size_full().flex();
        if self.kind == WidgetKind::Watchlist {
            return shown.flex_col().gap_1().p_2().children(self.samples(cx));
        }
        shown
            .items_center()
            .justify_center()
            .text_color(cx.theme().muted_foreground)
            .child(match self.kind {
                WidgetKind::Watchlist | WidgetKind::Chart => "The chart will be here",
                WidgetKind::Orders => "Open orders will be here",
                WidgetKind::Positions => "Positions will be here",
                WidgetKind::Trades => "Today’s trades will be here",
            })
    }
}

impl Placeholder {
    fn samples(&self, cx: &App) -> Vec<Button> {
        let chosen = self
            .widget
            .upgrade()
            .and_then(|widget| widget.read(cx).symbol(cx));
        let row = |(i, symbol): (usize, &str)| {
            let key = InstrumentKey::new(Exchange::Nse, symbol);
            let widget = self.widget.clone();
            Button::new(("sample", i))
                .label(key.to_string())
                .when(chosen.as_ref() == Some(&key), |row| row.primary())
                .on_click(move |_, _, cx| {
                    widget
                        .update(cx, |widget, cx| widget.choose(key.clone(), cx))
                        .ok();
                })
        };
        SAMPLES.into_iter().enumerate().map(row).collect()
    }
}
