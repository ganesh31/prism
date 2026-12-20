//! Desktop client. Phase 1 target: watchlist + candlestick chart fed by
//! prism-engine over REST/WebSocket. This is the starting shell.

use gpui_kit::component::button::*;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use prism_core::{Exchange, InstrumentKey};

struct Shell {
    engine_url: SharedString,
    watchlist: Vec<InstrumentKey>,
    selected: usize,
}

impl Shell {
    fn new() -> Self {
        Self {
            engine_url: std::env::var("PRISM_ENGINE_URL")
                .unwrap_or_else(|_| "http://127.0.0.1:5005".into())
                .into(),
            watchlist: ["INFY", "TCS", "HDFCBANK", "RELIANCE", "SBIN"]
                .into_iter()
                .map(|s| InstrumentKey::new(Exchange::Nse, s))
                .collect(),
            selected: 0,
        }
    }
}

impl Render for Shell {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = self.watchlist.iter().enumerate().map(|(i, key)| {
            let label: SharedString = key.to_string().into();
            Button::new(("watch", i))
                .label(label)
                .when(i == self.selected, |b| b.primary())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.selected = i;
                    cx.notify();
                }))
        });

        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .p_3()
                    .flex()
                    .justify_between()
                    .child("prism")
                    .child(format!("engine: {}", self.engine_url)),
            )
            .child(
                div()
                    .flex_1()
                    .flex()
                    .child(div().w(px(220.)).p_3().flex().flex_col().gap_2().children(rows))
                    .child(
                        div()
                            .flex_1()
                            .p_3()
                            .child(format!(
                                "Chart for {} goes here (Phase 1: GPU canvas candles)",
                                self.watchlist[self.selected]
                            )),
                    ),
            )
    }
}

fn main() {
    gpui_kit::application().run(|cx| {
        gpui_kit::init(cx);
        gpui_kit::open_window(WindowOptions::default(), cx, |_, cx| cx.new(|_| Shell::new()))
            .detach_and_log_err(cx);
    });
}
