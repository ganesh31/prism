//! The chart widget (docs/SPEC.md, Chart): asks the engine for its symbol's
//! candles, and moves the last one with each tick.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, NaiveDate};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Selectable as _, Sizable as _};
use gpui_kit::{
    Context, EventEmitter, IntoElement, ParentElement as _, Render, SharedString, Styled as _,
    Subscription, Task, Window, div,
};
use prism_calendar::Calendar;
use prism_core::{Candle, InstrumentKey};
use prism_feed::MarketHours;
use reqwest::Method;
use serde_json::{Value, json};

use crate::bar::said_plain;
use crate::engine;
use crate::link::{Answered, AskError};
use crate::quotes::{self, Ticked};
use crate::state::{self, Session};

pub mod clock;
pub mod series;
pub mod view;

use series::{Interval, Joined, Series};

const WAIT: Duration = Duration::from_secs(10);
/// How long after its end a candle is asked for.
const AFTER_END: Duration = Duration::from_secs(1);
/// Until history that failed is asked for again; doubled each time.
const FIRST_RETRY: Duration = Duration::from_secs(5);
const LAST_RETRY: Duration = Duration::from_secs(60);

/// The interval changed, which is saved.
pub struct IntervalChosen;

impl EventEmitter<IntervalChosen> for Chart {}

pub struct Chart {
    interval: Interval,
    hours: Arc<MarketHours>,
    /// `None` until a symbol is chosen.
    shown: Option<Shown>,
    /// The connection to the engine that the candles are kept up with.
    connection: Option<u64>,
    _heard: [Subscription; 2],
}

/// A symbol in the chart. Another symbol or interval replaces all of it, and
/// with it whatever is still on its way.
struct Shown {
    symbol: InstrumentKey,
    series: Series,
    newest: Newest,
    older: Older,
}

/// How the newest page stands. What comes next is in the task of each.
enum Newest {
    /// Asked for once the engine is connected.
    Offline,
    Asking {
        /// How long was waited, if it failed before.
        waited: Option<Duration>,
        _answer: Task<()>,
    },
    Here {
        /// Asks again when the candle now forming ends. `None` outside a
        /// session, until a tick says one has begun.
        end: Option<Task<()>>,
    },
    Failed {
        _again: Task<()>,
    },
    /// Asked for once the broker prices come from is logged in.
    NoLogin,
    /// The engine knows no such symbol; asked for with its next symbol list.
    Refused {
        why: String,
        symbols_at: Option<String>,
    },
}

/// How the candles before the first one stand.
enum Older {
    /// The newest page will say.
    Unknown,
    /// There are more, up to this day.
    More(NaiveDate),
    End,
}

/// A page of history as the engine sends it.
struct Page {
    candles: Vec<Candle>,
    older: Option<NaiveDate>,
}

impl Page {
    fn read(body: &Value) -> Option<Self> {
        let candle = |row: &Value| {
            let price = |name: &str| row[name].as_str()?.parse().ok();
            Some(Candle {
                time: DateTime::from_timestamp(row["timestamp"].as_i64()?, 0)?,
                open: price("open")?,
                high: price("high")?,
                low: price("low")?,
                close: price("close")?,
                volume: row["volume"].as_u64()?,
            })
        };
        let rows = body["data"].as_array()?.iter().map(candle);
        Some(Self {
            candles: rows.collect::<Option<_>>()?,
            older: match &body["older"] {
                Value::Null => None,
                day => Some(day.as_str()?.parse().ok()?),
            },
        })
    }
}

/// The request for the page that ends with a day, or the newest one.
fn path(symbol: &InstrumentKey, interval: Interval, end: Option<NaiveDate>) -> String {
    let exchange = json!(symbol.exchange);
    let interval = interval.to_string();
    let mut query = vec![
        ("symbol", symbol.symbol.clone()),
        ("exchange", exchange.as_str().unwrap_or_default().to_owned()),
        ("interval", interval),
    ];
    query.extend(end.map(|end| ("end_date", end.to_string())));
    let url = reqwest::Url::parse_with_params("http://engine/api/v1/history", query)
        .expect("a valid address");
    format!("{}?{}", url.path(), url.query().unwrap_or_default())
}

impl Chart {
    pub fn new(symbol: Option<InstrumentKey>, settings: &Value, cx: &mut Context<Self>) -> Self {
        let saved = settings["interval"].as_str();
        let mut this = Self {
            interval: saved.and_then(|s| s.parse().ok()).unwrap_or_default(),
            hours: Arc::new(MarketHours::new(Calendar::nse())),
            shown: None,
            connection: engine::of(cx).connection(),
            _heard: [
                cx.observe(&engine::the(cx), |this, _, cx| this.look(cx)),
                cx.subscribe(&quotes::the(cx), |this, _, Ticked(tick), cx| {
                    let shown = this.shown.as_mut();
                    if let Some(shown) = shown.filter(|shown| shown.symbol == tick.instrument) {
                        shown.series.tick(tick);
                        this.wait_for_end(cx);
                        cx.notify();
                    }
                }),
            ],
        };
        if let Some(symbol) = symbol {
            this.show(symbol, cx);
        }
        this
    }

    /// What is saved of a chart, besides its symbol.
    pub fn settings(&self) -> Value {
        json!({ "interval": self.interval.to_string() })
    }

    pub fn set_symbol(&mut self, symbol: InstrumentKey, cx: &mut Context<Self>) {
        if self.shown.as_ref().is_none_or(|now| now.symbol != symbol) {
            self.show(symbol, cx);
        }
    }

    pub fn set_interval(&mut self, interval: Interval, cx: &mut Context<Self>) {
        if self.interval != interval {
            self.interval = interval;
            if let Some(shown) = self.shown.take() {
                self.show(shown.symbol, cx);
            }
            cx.emit(IntervalChosen);
            cx.notify();
        }
    }

    /// Starts with no candles but what the last price says.
    fn show(&mut self, symbol: InstrumentKey, cx: &mut Context<Self>) {
        let mut series = Series::new(symbol.clone(), self.interval, self.hours.clone());
        if let Some(tick) = quotes::the(cx).read(cx).last(&symbol) {
            series.tick(tick);
        }
        self.shown = Some(Shown {
            symbol,
            series,
            newest: Newest::Offline,
            older: Older::Unknown,
        });
        if self.connection.is_some() {
            self.ask(None, cx);
        }
        cx.notify();
    }

    /// Looks at what the engine says now.
    fn look(&mut self, cx: &mut Context<Self>) {
        let engine = engine::of(cx);
        let connection = engine.connection();
        let changed = connection != self.connection;
        self.connection = connection;
        let Some(shown) = &mut self.shown else { return };
        if changed {
            shown.series.lost();
        }
        let Some(state) = engine.state() else {
            shown.newest = Newest::Offline;
            return cx.notify();
        };
        let again = match &shown.newest {
            _ if changed => true,
            Newest::NoLogin => state::source(engine.brokers())
                .is_some_and(|broker| state.session(&broker.id) == Some(Session::LoggedIn)),
            Newest::Refused { symbols_at, .. } => *symbols_at != state.symbols_at,
            _ => false,
        };
        if again {
            self.ask(None, cx);
        }
    }

    /// Asks for the newest page.
    fn ask(&mut self, waited: Option<Duration>, cx: &mut Context<Self>) {
        let Some(shown) = &mut self.shown else { return };
        let path = path(&shown.symbol, self.interval, None);
        let answered = engine::of(cx).ask(Method::GET, &path, None, WAIT);
        shown.newest = Newest::Asking {
            waited,
            _answer: cx.spawn(async move |this, cx| {
                let answered = answered.await;
                this.update(cx, |this, cx| this.take(answered, waited, cx))
                    .ok();
            }),
        };
        cx.notify();
    }

    /// Takes the newest page, or the reason there is none.
    fn take(&mut self, answered: Answered, waited: Option<Duration>, cx: &mut Context<Self>) {
        let now = clock::now(cx);
        let Some(shown) = &mut self.shown else { return };
        cx.notify();
        let page = match &answered {
            Ok(reply) if reply.status == 200 => Page::read(&reply.body),
            _ => None,
        };
        if let Some(page) = page {
            let joined = shown.series.newest(page.candles, now);
            if joined == Joined::Restarted || matches!(shown.older, Older::Unknown) {
                shown.older = page.older.map_or(Older::End, Older::More);
            }
            shown.newest = Newest::Here { end: None };
            return self.wait_for_end(cx);
        }
        let code = answered.as_ref().ok().and_then(|r| r.body["code"].as_str());
        shown.newest = match (&answered, code) {
            (_, Some("not_logged_in")) => Newest::NoLogin,
            (Ok(reply), Some("unknown_symbol" | "invalid_request")) => Newest::Refused {
                why: reply.body["message"].as_str().unwrap_or_default().into(),
                symbols_at: engine::of(cx)
                    .state()
                    .and_then(|state| state.symbols_at.clone()),
            },
            // The next connection asks.
            (Err(AskError::NotConnected), _) => Newest::Offline,
            _ => {
                let wait = waited.map_or(FIRST_RETRY, |waited| LAST_RETRY.min(waited * 2));
                Newest::Failed {
                    _again: Self::later(wait, Some(wait), cx),
                }
            }
        };
    }

    fn later(wait: Duration, waited: Option<Duration>, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            this.update(cx, |this, cx| this.ask(waited, cx)).ok();
        })
    }

    /// Asks again once the candle forming now has ended, and with it whatever
    /// a break in the feed left out.
    fn wait_for_end(&mut self, cx: &mut Context<Self>) {
        let now = clock::now(cx);
        if let Some(shown) = &mut self.shown
            && let Newest::Here { end: end @ None } = &mut shown.newest
            && let Some(at) = shown.series.end(now)
        {
            let left = (at - now).to_std().unwrap_or_default();
            *end = Some(Self::later(left + AFTER_END, None, cx));
        }
    }
}

impl Shown {
    /// What to say above the candles, or in place of them.
    fn note(&self) -> Option<String> {
        let none = self.series.bars().is_empty();
        let said = match &self.newest {
            Newest::Failed { .. }
            | Newest::Asking {
                waited: Some(_), ..
            } => "History unavailable",
            Newest::NoLogin => "Log in to Nuvama to see candles",
            Newest::Refused { why, .. } => why,
            Newest::Offline if none => "Waiting for the engine",
            Newest::Asking { .. } if none => "Loading…",
            Newest::Here { .. } if none => "No candles for this symbol",
            _ => return None,
        };
        Some(said.to_owned())
    }
}

/// With a comma after each three digits, as in `1,234,567`.
fn grouped(number: u64) -> String {
    let digits = number.to_string();
    let mut text = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

fn readout(candle: &Candle) -> String {
    let [o, h, l, c] = [candle.open, candle.high, candle.low, candle.close].map(quotes::price);
    format!("O {o} H {h} L {l} C {c} V {}", grouped(candle.volume))
}

impl Chart {
    /// It is part of the chart and not of the dock's title, so a popped-out
    /// window has it too.
    fn header(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let shown = self.shown.as_ref();
        let symbol = shown.map(|shown| said_plain("symbol", shown.symbol.to_string()));
        let button = |interval: Interval| {
            let title = interval.title();
            Button::new(SharedString::from(format!("interval-{title}")))
                .label(title)
                .ghost()
                .xsmall()
                .flex_none()
                .selected(interval == self.interval)
                .on_click(cx.listener(move |this, _, _, cx| this.set_interval(interval, cx)))
        };
        let last = shown.and_then(|shown| shown.series.bars().last());
        div()
            .flex()
            .flex_none()
            .flex_wrap()
            .items_center()
            .gap_x_2()
            .px_2()
            .py_1()
            .children(symbol)
            .child(div().flex().children(Interval::CHOICES.map(button)))
            .children(last.map(|candle| {
                div()
                    .text_color(cx.theme().muted_foreground)
                    .child(said_plain("readout", readout(candle)))
            }))
    }
}

impl Render for Chart {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let note = match &self.shown {
            Some(shown) => shown.note(),
            None => Some("Choose a symbol in a watchlist".into()),
        };
        let muted = cx.theme().muted_foreground;
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(self.header(cx))
            .children(note.map(|note| {
                div()
                    .flex_none()
                    .px_2()
                    .text_color(muted)
                    .child(said_plain("chart-note", note))
            }))
            .child(div().flex_1().min_h_0())
    }
}
