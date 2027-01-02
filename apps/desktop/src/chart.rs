//! The chart widget (docs/SPEC.md, Chart): asks the engine for its symbol's
//! candles, and moves the last one with each tick.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, NaiveDate, Utc};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Escape, Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{ActiveTheme as _, Icon, Selectable as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Context, DispatchPhase, Entity, EventEmitter,
    HitboxBehavior, InteractiveElement as _, IntoElement, MouseButton, MouseDownEvent,
    MouseExitEvent, MouseMoveEvent, MouseUpEvent, ParentElement as _, PinchEvent, Pixels, Point,
    Render, ScrollEvent, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription,
    Task, Window, canvas, div,
};
use prism_calendar::Calendar;
use prism_core::{Candle, InstrumentKey, ist_date};
use prism_feed::MarketHours;
use reqwest::Method;
use rust_decimal::Decimal;
use serde_json::{Value, json};

use crate::bar::said_plain;
use crate::charts::Sync;
use crate::link::{Answered, AskError};
use crate::quotes::{self, Ticked};
use crate::state::{self, Session};
use crate::{charts, engine, icons};

pub mod clock;
pub mod draw;
pub mod series;
pub mod view;

use draw::{Cross, picture};
use series::{Interval, Joined, Series};
use view::{Scale, Stretch, View, same_time};

const WAIT: Duration = Duration::from_secs(10);
/// How long after its end a candle is asked for.
const AFTER_END: Duration = Duration::from_secs(1);
/// Until history that failed is asked for again; doubled each time.
const FIRST_RETRY: Duration = Duration::from_secs(5);
const LAST_RETRY: Duration = Duration::from_secs(60);
/// How much a point of scrolling zooms.
const ZOOM: f32 = 0.005;

/// Something changed in it that is saved.
pub struct Changed;

impl EventEmitter<Changed> for Chart {}

pub struct Chart {
    interval: Interval,
    hours: Arc<MarketHours>,
    /// `None` until a symbol is chosen.
    shown: Option<Shown>,
    /// The connection to the engine that the candles are kept up with.
    connection: Option<u64>,
    /// Whether the broker prices come from was logged in, if that is known.
    logged_in: Option<bool>,
    view: View,
    /// Where the chart was last drawn, with its axes. `None` while it never
    /// was, as in a tab behind another.
    place: Option<Bounds<Pixels>>,
    pointer: Pointer,
    /// Minutes being typed. Otherwise the box is a button that says what the
    /// chart shows.
    typing: Option<Typing>,
    _heard: [Subscription; 2],
}

/// A text box for minutes. Like any text box it belongs to one window.
struct Typing {
    window: AnyWindowHandle,
    input: Entity<InputState>,
    _heard: Subscription,
}

/// A candle and a price under the pointer, for the other charts.
#[derive(Clone, Debug, PartialEq)]
pub struct Pointed {
    symbol: InstrumentKey,
    interval: Interval,
    time: DateTime<Utc>,
    price: Option<Decimal>,
}

/// Where the pointer is.
#[derive(Clone)]
enum Pointer {
    Away,
    /// On another chart.
    Elsewhere(Pointed),
    Over(Point<Pixels>),
    /// The button was pressed on the chart and is still down.
    Drags(Point<Pixels>),
}

/// A symbol in the chart. Another symbol or interval replaces all of it, and
/// with it whatever is still on its way.
struct Shown {
    symbol: InstrumentKey,
    series: Series,
    newest: Newest,
    older: Older,
    /// What another chart shows, while this one can't show all of it yet.
    follows: Option<Stretch>,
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
        /// Asks again when the next candle has ended that was not final when
        /// the page was asked for. `None` if the exchange's hours are not
        /// known.
        next: Option<Next>,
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

struct Next {
    at: DateTime<Utc>,
    _ask: Task<()>,
}

/// How the candles before the first one stand.
enum Older {
    /// The newest page will say.
    Unknown,
    /// There are more, up to this day. Asked for when they are needed.
    More(NaiveDate),
    Asking {
        /// How long was waited, if it failed before.
        waited: Option<Duration>,
        _answer: Task<()>,
    },
    Failed {
        until: NaiveDate,
        _again: Task<()>,
    },
    End,
}

/// A page of history as the engine sends it.
struct Page {
    candles: Vec<Candle>,
    older: Option<NaiveDate>,
}

impl Older {
    fn after(older: Option<NaiveDate>) -> Self {
        older.map_or(Self::End, Self::More)
    }
}

impl Page {
    fn read(answered: &Answered) -> Option<Self> {
        let body = match answered {
            Ok(reply) if reply.status == 200 => &reply.body,
            _ => return None,
        };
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
            logged_in: logged_in(cx),
            view: View::default(),
            place: None,
            typing: None,
            pointer: Pointer::Away,
            _heard: [
                cx.observe(&engine::the(cx), |this, _, cx| this.look(cx)),
                cx.subscribe(&quotes::the(cx), |this, _, Ticked(tick), cx| {
                    let shown = this.shown.as_mut();
                    if let Some(shown) = shown.filter(|shown| shown.symbol == tick.instrument) {
                        shown.keep_place(&mut this.view, |series| series.tick(tick));
                        this.catch_up_with_time(cx);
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

    pub fn interval(&self) -> Interval {
        self.interval
    }

    /// An interval was clicked in this chart.
    fn choose_interval(&mut self, interval: Interval, cx: &mut Context<Self>) {
        self.set_interval(interval, cx);
        charts::interval_chosen(&cx.entity(), interval, cx);
    }

    pub fn set_interval(&mut self, interval: Interval, cx: &mut Context<Self>) {
        self.stop_typing(cx);
        if self.interval != interval {
            self.interval = interval;
            if let Some(shown) = self.shown.take() {
                self.show(shown.symbol, cx);
            }
            cx.emit(Changed);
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
            follows: None,
        });
        self.view.ahead = View::default().ahead;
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
        let before = std::mem::replace(&mut self.logged_in, logged_in(cx));
        let login = before == Some(false) && self.logged_in == Some(true);
        let Some(shown) = &mut self.shown else { return };
        if changed || login {
            shown.series.lost();
        }
        let Some(state) = engine.state() else {
            shown.newest = Newest::Offline;
            return cx.notify();
        };
        let again = match &shown.newest {
            _ if changed || login => true,
            Newest::NoLogin => self.logged_in == Some(true),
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
        let asked = clock::now(cx);
        let path = path(&shown.symbol, self.interval, None);
        let answered = engine::of(cx).ask(Method::GET, &path, None, WAIT);
        shown.newest = Newest::Asking {
            waited,
            _answer: cx.spawn(async move |this, cx| {
                let answered = answered.await;
                this.update(cx, |this, cx| this.take(answered, asked, waited, cx))
                    .ok();
            }),
        };
        cx.notify();
    }

    /// Takes the newest page, or the reason there is none.
    fn take(
        &mut self,
        answered: Answered,
        asked: DateTime<Utc>,
        waited: Option<Duration>,
        cx: &mut Context<Self>,
    ) {
        let Some(shown) = &mut self.shown else { return };
        cx.notify();
        if let Some(page) = Page::read(&answered) {
            let newest = |series: &mut Series| series.newest(page.candles, asked);
            let joined = shown.keep_place(&mut self.view, newest);
            if joined == Joined::Restarted {
                self.view.ahead = View::default().ahead;
            }
            // A candle that has ended since is not final yet.
            let end = shown.series.next_end(asked);
            shown.newest = Newest::Here {
                next: end.map(|end| Self::after(end, cx)),
            };
            match &shown.older {
                _ if joined == Joined::Restarted => {
                    shown.older = Older::after(page.older);
                    shown.follows = None;
                }
                Older::Unknown => {
                    shown.older = Older::after(page.older);
                    self.catch_up();
                }
                // The engine answers again.
                Older::Failed { until, .. } => shown.older = Older::More(*until),
                _ => {}
            }
            return self.fill(cx);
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
            (Err(AskError::NotConnected), _) if self.connection.is_none() => Newest::Offline,
            _ => {
                let wait = next_wait(waited);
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

    fn after(end: DateTime<Utc>, cx: &mut Context<Self>) -> Next {
        let at = end + AFTER_END;
        let left = (at - clock::now(cx)).to_std().unwrap_or_default();
        Next {
            at,
            _ask: Self::later(left, None, cx),
        }
    }

    /// Asks again if a candle has ended since the newest page. The timer for it
    /// stands still while the computer sleeps, so this looks at the clock.
    fn catch_up_with_time(&mut self, cx: &mut Context<Self>) {
        let now = clock::now(cx);
        if let Some(shown) = &self.shown
            && let Newest::Here { next: Some(next) } = &shown.newest
            && now > next.at
        {
            self.ask(None, cx);
        }
    }
}

/// Whether the broker prices come from is logged in, if the engine has said.
fn logged_in(cx: &App) -> Option<bool> {
    let engine = engine::of(cx);
    let broker = state::source(engine.brokers())?;
    let session = engine.state()?.session(&broker.id)?;
    Some(session == Session::LoggedIn)
}

/// How long to wait after a request failed, if so long was waited before it.
fn next_wait(waited: Option<Duration>) -> Duration {
    waited.map_or(FIRST_RETRY, |waited| LAST_RETRY.min(waited * 2))
}

/// The pages before the first candle.
impl Chart {
    /// Asks for the next one if the view comes near its first candle.
    fn fill(&mut self, cx: &mut Context<Self>) {
        let width = self.size().0;
        if let Some(shown) = &self.shown
            && let Older::More(until) = shown.older
            && self.connection.is_some()
            && width > 0.
            && self.view.wants_older(width, shown.series.bars().len())
        {
            self.ask_older(until, None, cx);
        }
    }

    fn ask_older(&mut self, until: NaiveDate, waited: Option<Duration>, cx: &mut Context<Self>) {
        let Some(shown) = &mut self.shown else { return };
        let path = path(&shown.symbol, self.interval, Some(until));
        let answered = engine::of(cx).ask(Method::GET, &path, None, WAIT);
        shown.older = Older::Asking {
            waited,
            _answer: cx.spawn(async move |this, cx| {
                let answered = answered.await;
                this.update(cx, |this, cx| this.take_older(&answered, until, waited, cx))
                    .ok();
            }),
        };
        cx.notify();
    }

    fn take_older(
        &mut self,
        answered: &Answered,
        until: NaiveDate,
        waited: Option<Duration>,
        cx: &mut Context<Self>,
    ) {
        let Some(shown) = &mut self.shown else { return };
        cx.notify();
        if let Some(page) = Page::read(answered) {
            shown.series.older(page.candles);
            shown.older = Older::after(page.older.filter(|day| *day < until));
            self.catch_up();
            return self.fill(cx);
        }
        let wait = next_wait(waited);
        shown.older = Older::Failed {
            until,
            _again: cx.spawn(async move |this, cx| {
                cx.background_executor().timer(wait).await;
                this.update(cx, |this, cx| this.ask_older(until, Some(wait), cx))
                    .ok();
            }),
        };
    }
}

/// The view and the mouse.
impl Chart {
    /// The width and the height of the plot.
    fn size(&self) -> (f32, f32) {
        let size = self.place.map(|place| draw::plot(place).size);
        let size = size.unwrap_or_default();
        (size.width.as_f32(), size.height.as_f32())
    }

    fn count(&self) -> usize {
        self.shown.as_ref().map_or(0, |s| s.series.bars().len())
    }

    /// It was drawn here. This must not draw it again: for a moment two
    /// windows can draw the same chart, each in its own place.
    fn placed(&mut self, place: Bounds<Pixels>, cx: &mut Context<Self>) {
        let first = self.place.replace(place).is_none();
        if first {
            self.catch_up();
        }
        self.view.stop(self.size().0, self.count());
        self.catch_up_with_time(cx);
        self.fill(cx);
    }

    /// You change what is in view.
    fn look_at(&mut self, change: impl FnOnce(&mut View, f32, usize), cx: &mut Context<Self>) {
        let (width, count) = (self.size().0, self.count());
        if width > 0. {
            change(&mut self.view, width, count);
            if let Some(shown) = &mut self.shown {
                shown.follows = None;
            }
            self.fill(cx);
            cx.notify();
            if !self.moves_alone()
                && let Some(stretch) = self.stretch()
            {
                charts::moved(&cx.entity(), stretch, cx);
            }
            self.tell_pointer(cx);
        }
    }

    /// A chart of typed minutes has no part in Time range sync.
    pub fn moves_alone(&self) -> bool {
        self.typed_interval().is_some()
    }

    /// Shows the stretch of time that another chart does.
    pub fn follow(&mut self, stretch: Stretch, cx: &mut Context<Self>) {
        if let Some(shown) = &mut self.shown {
            shown.follows = Some(stretch);
            self.catch_up();
            self.fill(cx);
            cx.notify();
        }
    }

    /// Goes where the other chart is, as far as there are candles.
    fn catch_up(&mut self) {
        let width = self.size().0;
        if let Some(shown) = &mut self.shown
            && let Some(stretch) = &shown.follows
            && width > 0.
        {
            let bars = shown.series.bars();
            self.view.follow(stretch, width, bars, self.interval);
            let all = bars.first().is_some_and(|bar| bar.time <= stretch.start);
            if all || matches!(shown.older, Older::End) {
                shown.follows = None;
            }
        }
    }

    /// Time range sync was turned off: candles still to come move nothing.
    pub fn stop_following(&mut self) {
        if let Some(shown) = &mut self.shown {
            shown.follows = None;
        }
    }

    /// Marks what another chart has under the pointer.
    pub fn point(&mut self, at: Option<Pointed>, cx: &mut Context<Self>) {
        if let Pointer::Drags(_) = self.pointer {
            return;
        }
        self.pointer = at.map_or(Pointer::Away, Pointer::Elsewhere);
        cx.notify();
    }

    /// Lets the other charts mark what is under the pointer here.
    fn tell_pointer(&self, cx: &mut Context<Self>) {
        let cross = self.cross();
        let bar = |i: usize| self.shown.as_ref()?.series.bars().get(i);
        let at = cross.candle.and_then(|i| {
            Some(Pointed {
                symbol: self.shown.as_ref()?.symbol.clone(),
                interval: self.interval,
                time: bar(i)?.time,
                price: cross.price,
            })
        });
        charts::pointed(&cx.entity(), at, cx);
    }

    fn pressed(&mut self, event: &MouseDownEvent, cx: &mut Context<Self>) {
        self.pointer = Pointer::Drags(event.position);
        if event.click_count == 2 {
            self.look_at(|view, _, _| *view = View::default(), cx);
        }
        cx.notify();
    }

    fn released(&mut self, at: Point<Pixels>, cx: &mut Context<Self>) {
        self.pointer = Pointer::Over(at);
        self.tell_pointer(cx);
        cx.notify();
    }

    /// The pointer moved, `over` the chart or not.
    fn moved(&mut self, event: &MouseMoveEvent, over: bool, cx: &mut Context<Self>) {
        let at = event.position;
        match self.pointer {
            Pointer::Drags(from) if event.pressed_button == Some(MouseButton::Left) => {
                self.pointer = Pointer::Drags(at);
                let dx = (at.x - from.x).as_f32();
                self.look_at(|view, width, count| view.pan(dx, width, count), cx);
            }
            _ if over => {
                self.pointer = Pointer::Over(at);
                self.tell_pointer(cx);
                cx.notify();
            }
            Pointer::Away | Pointer::Elsewhere(_) => {}
            Pointer::Over(_) | Pointer::Drags(_) => self.left(cx),
        }
    }

    fn left(&mut self, cx: &mut Context<Self>) {
        self.pointer = Pointer::Away;
        charts::pointed(&cx.entity(), None, cx);
        cx.notify();
    }

    /// Up and down zooms at the pointer, sideways pans.
    fn scrolled(&mut self, event: &ScrollEvent, window: &Window, cx: &mut Context<Self>) {
        let by = event.delta.pixel_delta(window.line_height());
        let (x, y) = (by.x.as_f32(), by.y.as_f32());
        if x.abs() > y.abs() {
            self.look_at(|view, width, count| view.pan(x, width, count), cx);
        } else {
            self.zoomed((y * ZOOM).exp(), event.position, cx);
        }
    }

    fn zoomed(&mut self, factor: f32, at: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(place) = self.place else { return };
        let x = (at.x - place.origin.x).as_f32();
        let zoom = |view: &mut View, width, count| view.zoom(factor, x, width, count);
        self.look_at(zoom, cx);
    }

    /// The time in view.
    pub fn stretch(&self) -> Option<Stretch> {
        let bars = self.shown.as_ref()?.series.bars();
        self.view.stretch(self.size().0, bars, self.interval)
    }

    /// What the pointer is on.
    pub fn cross(&self) -> Cross {
        let Some(shown) = &self.shown else {
            return Cross::default();
        };
        let bars = shown.series.bars();
        let at = match &self.pointer {
            Pointer::Away => return Cross::default(),
            Pointer::Elsewhere(at) => {
                return Cross {
                    candle: same_time(bars, self.interval, (at.time, at.interval)),
                    price: at.price.filter(|_| at.symbol == shown.symbol),
                };
            }
            Pointer::Over(at) | Pointer::Drags(at) => *at,
        };
        let plot = self.place.map(draw::plot);
        let Some(plot) = plot.filter(|plot| plot.contains(&at)) else {
            return Cross::default();
        };
        let (width, height) = self.size();
        let (x, y) = (at.x - plot.origin.x, at.y - plot.origin.y);
        let scale = Scale::fit(&bars[self.view.visible(width, bars.len())]);
        Cross {
            candle: self.view.index_at(x.as_f32(), width, bars.len()),
            price: scale.map(|scale| scale.price_at(y.as_f32(), height)),
        }
    }
}

impl Shown {
    /// Changes the candles. A view that was panned back stays where it is.
    fn keep_place<R>(&mut self, view: &mut View, change: impl FnOnce(&mut Series) -> R) -> R {
        let bars = self.series.bars();
        // Of the candles in view, the last one.
        let back = (-view.ahead).max(0.) as usize;
        let at = bars.len().checked_sub(back + 1).map(|i| bars[i].time);
        let after = |series: &Series| {
            let bars = series.bars();
            bars.len() - bars.partition_point(|bar| Some(bar.time) <= at)
        };
        let before = after(&self.series);
        let changed = change(&mut self.series);
        view.added(after(&self.series).saturating_sub(before));
        changed
    }

    /// Whether the first page is still on its way.
    fn loading(&self) -> bool {
        matches!(self.newest, Newest::Asking { waited: None, .. })
            && matches!(self.older, Older::Unknown)
    }

    fn older_fails(&self) -> bool {
        matches!(
            self.older,
            Older::Failed { .. }
                | Older::Asking {
                    waited: Some(_),
                    ..
                }
        )
    }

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
            _ if self.loading() => "Loading…",
            Newest::Here { .. } | Newest::Asking { .. } if self.older_fails() => {
                "History unavailable"
            }
            Newest::Here { .. } | Newest::Asking { .. } if none => match self.older {
                Older::End => "No candles for this symbol",
                _ => "Loading…",
            },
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
    fn header(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let (minutes, hint) = self.minutes(window, cx);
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
                .on_click(cx.listener(move |this, _, _, cx| this.choose_interval(interval, cx)))
        };
        let bars = shown.map_or(&[][..], |shown| shown.series.bars());
        let pointed = self.cross().candle.and_then(|i| bars.get(i));
        let text = div()
            .flex()
            .flex_1()
            .min_w_0()
            .flex_wrap()
            .items_center()
            .gap_x_2()
            .children(symbol)
            .child(
                div()
                    .flex()
                    .items_center()
                    .children(Interval::CHOICES.map(button))
                    .child(minutes),
            )
            .children(hint)
            .children(pointed.or(bars.last()).map(|candle| {
                div()
                    .text_color(cx.theme().muted_foreground)
                    .child(said_plain("readout", readout(candle)))
            }));
        div()
            .flex()
            .flex_none()
            .items_start()
            .gap_x_2()
            .px_2()
            .py_1()
            .child(text)
            .children(charts::several(cx).then(|| self.sync(cx)))
    }

    /// The interval on screen, if no button has it.
    fn typed_interval(&self) -> Option<Interval> {
        Some(self.interval).filter(|now| !Interval::CHOICES.contains(now))
    }

    /// The minutes of a full session of the symbol, or of a day where that
    /// isn't known.
    fn most_minutes(&self, cx: &App) -> u32 {
        let today = ist_date(clock::now(cx));
        let shown = self.shown.as_ref();
        let full = shown.and_then(|shown| self.hours.full_session(&shown.symbol, today));
        full.and_then(|full| full.try_into().ok())
            .unwrap_or(24 * 60)
    }

    fn type_minutes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| {
            // Where the system has no menu of its own, one on a right click
            // takes the focus, which ends the typing.
            InputState::new(window, cx)
                .placeholder("min")
                .context_menu(false)
        });
        input.update(cx, |input, cx| input.focus(window, cx));
        let heard = cx.subscribe(&input, |this, input, event, cx| match event {
            InputEvent::Change => cx.notify(),
            InputEvent::PressEnter { .. } => {
                let most = this.most_minutes(cx);
                if let Some(interval) = Interval::typed(&input.read(cx).value(), most) {
                    this.choose_interval(interval, cx);
                }
            }
            InputEvent::Blur => this.stop_typing(cx),
            InputEvent::Focus => {}
        });
        self.typing = Some(Typing {
            window: window.window_handle(),
            input,
            _heard: heard,
        });
        cx.notify();
    }

    fn stop_typing(&mut self, cx: &mut Context<Self>) {
        self.typing = None;
        cx.notify();
    }

    /// The box for minutes, and what it takes if that is not what was typed.
    /// Together they could wrap, and the buttons move while you type.
    fn minutes(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (impl IntoElement + use<>, Option<impl IntoElement + use<>>) {
        let here = window.window_handle();
        // It was being typed in the other window.
        self.typing.take_if(|typing| typing.window != here);
        let danger = cx.theme().danger;
        let now = self.typed_interval().map(Interval::title);
        let label = match &now {
            Some(now) => format!("Minutes {now}"),
            None => "Minutes".into(),
        };
        let (inside, hint) = match &self.typing {
            Some(Typing { input, .. }) => {
                let text = input.read(cx).value();
                let most = (!text.trim().is_empty()).then(|| self.most_minutes(cx));
                let most = most.filter(|most| Interval::typed(&text, *most).is_none());
                let input = Input::new(input)
                    .xsmall()
                    .appearance(false)
                    .when(most.is_some(), |input| input.text_color(danger));
                let hint = most.map(|most| format!("1 to {most} minutes"));
                (input.into_any_element(), hint)
            }
            None => {
                let button = Button::new("type-minutes")
                    .selected(now.is_some())
                    .label(now.unwrap_or_else(|| "min".into()))
                    .ghost()
                    .xsmall()
                    .w_full()
                    .on_click(cx.listener(|this, _, window, cx| this.type_minutes(window, cx)));
                (button.into_any_element(), None)
            }
        };
        let part = div().id("minutes");
        #[cfg(test)]
        let part = gpui_kit::TestSupportExt::test_support(part);
        let part = part
            .w_12()
            .flex_none()
            .aria_label(label)
            .on_action(cx.listener(|this, _: &Escape, _, cx| this.stop_typing(cx)))
            .child(inside);
        let hint = hint.map(|hint| {
            let hint = said_plain("minutes-hint", hint);
            div().flex_none().text_color(danger).child(hint)
        });
        (part, hint)
    }

    /// What all charts have in common, as in OpenAlgo. It is one setting for
    /// the whole workspace, found in each of them.
    fn sync(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let now = charts::sync(cx);
        type Of = fn(&mut Sync) -> &mut bool;
        let kinds: [(&str, Of); 4] = [
            ("Symbol", |sync| &mut sync.symbol),
            ("Interval", |sync| &mut sync.interval),
            ("Crosshair", |sync| &mut sync.crosshair),
            ("Time range", |sync| &mut sync.time),
        ];
        let kinds = kinds.map(|(title, of)| {
            let (mut is, mut turned) = (now, now);
            let on = *of(&mut is);
            *of(&mut turned) = !on;
            (title, on, turned)
        });
        let on = kinds.iter().filter(|(_, on, _)| *on);
        let on: Vec<_> = on.map(|(title, ..)| *title).collect();
        let tip = match on.is_empty() {
            true => "Chart sync is off".into(),
            false => format!("Same in every chart: {}", on.join(", ")),
        };
        let this = cx.weak_entity();
        Button::new("chart-sync")
            .icon(Icon::empty().path(icons::LINK))
            .accessibility_label("Chart sync")
            .tooltip(tip)
            .ghost()
            .xsmall()
            .flex_none()
            .selected(!on.is_empty())
            .dropdown_menu(move |menu, _, _| {
                let menu = menu.label("Same in every chart");
                kinds.into_iter().fold(menu, |menu, (title, on, turned)| {
                    let this = this.clone();
                    let item = PopupMenuItem::new(title).checked(on);
                    menu.item(item.on_click(move |_, _, cx| {
                        // Not from within this chart: it changes them all.
                        charts::set_sync(turned, cx);
                        this.update(cx, |_, cx| cx.emit(Changed)).ok();
                        cx.refresh_windows();
                    }))
                })
            })
    }
}

impl Chart {
    fn canvas(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let (this, drawn) = (cx.entity(), cx.entity());
        let canvas = canvas(
            move |place, window, cx| {
                // Drawing can't change what is drawn.
                let placed = this.clone();
                cx.defer(move |cx| placed.update(cx, |this, cx| this.placed(place, cx)));
                window.insert_hitbox(place, HitboxBehavior::Normal)
            },
            move |place, hitbox, window, cx| {
                if let Some(picture) = drawn.read(cx).picture(place) {
                    let live = drawn.read(cx).connection.is_some();
                    draw::paint(&picture, place, live, window, cx);
                }
                // A drag goes on outside the chart, so these are heard for
                // the whole window.
                let this = drawn.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                    if phase == DispatchPhase::Bubble {
                        let over = hitbox.is_hovered(window);
                        this.update(cx, |this, cx| this.moved(event, over, cx));
                    }
                });
                let this = drawn.clone();
                window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                    if phase == DispatchPhase::Capture
                        && matches!(this.read(cx).pointer, Pointer::Drags(_))
                    {
                        this.update(cx, |this, cx| this.released(event.position, cx));
                    }
                });
                window.on_mouse_event(move |_: &MouseExitEvent, _, _, cx| {
                    if matches!(drawn.read(cx).pointer, Pointer::Over(_)) {
                        drawn.update(cx, |this, cx| this.left(cx));
                    }
                });
            },
        );
        let plot = div().id("plot");
        #[cfg(test)]
        let plot = gpui_kit::TestSupportExt::test_support(plot);
        plot.size_full()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event, _, cx| this.pressed(event, cx)),
            )
            .on_scroll(cx.listener(|this, event, window, cx| {
                this.scrolled(event, window, cx);
                cx.stop_propagation();
            }))
            .on_pinch(cx.listener(|this, event: &PinchEvent, _, cx| {
                this.zoomed(1. + event.delta, event.position, cx);
                cx.stop_propagation();
            }))
            .child(canvas.size_full())
    }

    /// What to draw here, if there is anything.
    fn picture(&self, place: Bounds<Pixels>) -> Option<draw::Picture> {
        let shown = self.shown.as_ref().filter(|shown| !shown.loading())?;
        let size = draw::plot(place).size;
        let size = (size.width.as_f32(), size.height.as_f32());
        let bars = shown.series.bars();
        let mut view = self.view;
        view.stop(size.0, bars.len());
        Some(picture(bars, self.interval, &view, size, self.cross()))
    }
}

impl Render for Chart {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let note = match &self.shown {
            Some(shown) => shown.note(),
            None => Some("Choose a symbol in a watchlist".into()),
        };
        let muted = cx.theme().muted_foreground;
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(self.header(window, cx))
            .children(note.map(|note| {
                div()
                    .flex_none()
                    .px_2()
                    .text_color(muted)
                    .child(said_plain("chart-note", note))
            }))
            .child(div().flex_1().min_h_0().child(self.canvas(cx)))
    }
}
