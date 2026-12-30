//! What a widget shows until its own ticket builds it (P-24, P-25, P-31).

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Disableable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyView, App, AppContext as _, Context, IntoElement, ParentElement as _, Render, Styled as _,
    Window, div,
};
use prism_core::{Exchange, InstrumentKey};

use crate::charts;
use crate::kind::WidgetKind;

/// Symbols to choose from, until watchlists are real (P-24).
const SAMPLES: [&str; 5] = ["INFY", "TCS", "HDFCBANK", "RELIANCE", "SBIN"];

struct Placeholder {
    kind: WidgetKind,
}

pub fn content(kind: WidgetKind, cx: &mut App) -> AnyView {
    cx.new(|_| Placeholder { kind }).into()
}

impl Render for Placeholder {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let shown = div().size_full().flex();
        if self.kind == WidgetKind::Watchlist {
            return shown.flex_col().gap_1().p_2().children(samples(cx));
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

fn samples(cx: &App) -> Vec<Button> {
    let (chosen, nowhere) = (charts::symbol(cx), charts::active(cx).is_none());
    let row = |(i, symbol): (usize, &str)| {
        let key = InstrumentKey::new(Exchange::Nse, symbol);
        Button::new(("sample", i))
            .label(key.to_string())
            .disabled(nowhere)
            .when(chosen.as_ref() == Some(&key), |row| row.primary())
            .on_click(move |_, _, cx| charts::choose(&key, cx))
    };
    SAMPLES.into_iter().enumerate().map(row).collect()
}
