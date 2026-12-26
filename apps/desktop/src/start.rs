//! The start screen (docs/SPEC.md, Desktop app): each time the app opens you
//! choose where orders go, and the widgets then show only that. Switch in the
//! bar leads back here.
//!
//! You go in when the engine reports the choice, not on the click. If there are
//! no live prices, the login that brings them is offered first.

use std::time::Duration;

use gpui_kit::base::{h_flex, v_flex};
use gpui_kit::component::button::Button;
use gpui_kit::component::{ActiveTheme as _, Disableable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, Context, Div, Entity, EventEmitter, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Task, Window, div, px,
};
use reqwest::Method;
use serde_json::json;

use crate::bar::{Answer, ask, notify, said_plain, set_up};
use crate::engine;
use crate::link::AskError;
use crate::prices::Prices;
use crate::state::{self, BrokerRow, EngineState, PAPER, Session};

/// The engine may hold a switch back for over 10 s.
const WAIT: Duration = Duration::from_secs(20);
/// After a yes, its next status should have the choice within a second.
const REPORT: Duration = Duration::from_secs(5);
const NO_ANSWER: &str = "No answer from the engine: choose again";
const NOT_SAVED: &str = "Your choice could not be saved: it counts until the engine stops";
const OTHER_VERSION: &str =
    "This engine and the app are of different versions: stop the engine, then start it again";

pub enum StartEvent {
    /// To the workspace.
    GoIn,
}

pub struct Start {
    /// You came back with Switch, and can leave again.
    again: bool,
    /// The choice the engine has not reported yet.
    choosing: Option<String>,
    /// The choice whose request is open. It could still be made after the
    /// connection is lost, when nobody waits for it any more.
    pending: Option<String>,
    /// Follows that request.
    request: Task<()>,
    /// The choice is made, and the login for live prices is offered.
    offering: bool,
    prices: Entity<Prices>,
    _engine: Subscription,
}

impl EventEmitter<StartEvent> for Start {}

impl Start {
    pub fn new(prices: Entity<Prices>, cx: &mut Context<Self>) -> Self {
        Self {
            again: false,
            choosing: None,
            pending: None,
            request: Task::ready(()),
            offering: false,
            prices,
            _engine: cx.observe(&engine::the(cx), |this, _, cx| this.look(cx)),
        }
    }

    /// Asks again, after Switch.
    pub fn again(&mut self, cx: &mut Context<Self>) {
        (self.again, self.choosing, self.offering) = (true, None, false);
        cx.notify();
    }

    /// Goes on if the engine now reports what was waited for.
    fn look(&mut self, cx: &mut Context<Self>) {
        cx.notify();
        let state = engine::of(cx).state();
        let made = |id: &mut String| state.is_some_and(|state| state.uses(id));
        self.pending.take_if(made);
        if self.offering && source(cx).is_some_and(|(_, session)| session == Session::LoggedIn) {
            return self.go_in(cx);
        }
        let Some(id) = &self.choosing else {
            return;
        };
        let engine = engine::the(cx);
        let state = engine.read(cx).state();
        match state.filter(|state| state.session(id) == Some(Session::LoggedIn)) {
            Some(state) if state.uses(id) => self.chosen(cx),
            // Still waiting for it.
            Some(_) => {}
            // The engine is gone, or the broker's session is: it may take
            // orders there already, but would refuse each.
            None => self.choosing = None,
        }
    }

    /// The choice is made. After Switch the bar has the login, so the offer
    /// is only for the first time.
    fn chosen(&mut self, cx: &mut Context<Self>) {
        self.choosing = None;
        let out = source(cx).is_some_and(|(_, session)| session != Session::LoggedIn);
        if self.again || !out {
            return self.go_in(cx);
        }
        self.offering = true;
        cx.notify();
    }

    fn go_in(&mut self, cx: &mut Context<Self>) {
        (self.choosing, self.offering) = (None, false);
        cx.emit(StartEvent::GoIn);
    }

    /// Sends orders to this broker, or to paper. The engine refuses while
    /// orders are open, and then you are asked.
    fn choose(&mut self, id: String, sure: bool, window: &mut Window, cx: &mut Context<Self>) {
        let engine = engine::the(cx);
        let engine = engine.read(cx);
        let Some(state) = engine.state() else {
            return notify(window, cx, "Not changed: the engine is not connected");
        };
        if state.uses(&id) {
            return self.chosen(cx);
        }
        let from = match state.replaying {
            true => state.choice().unwrap_or(PAPER),
            false => &state.orders_to,
        };
        let from = state::name(from, engine.brokers()).to_owned();
        let mut body = json!({ "broker": match id == PAPER {
            true => json!({ "paper_mode": true }),
            false => json!({ "active": id, "paper_mode": false }),
        } });
        if sure {
            body["confirm"] = json!(true);
        }
        let answered = engine.ask(Method::PUT, "/api/v1/settings", Some(body), WAIT);
        let to = id.clone();
        self.request = cx.spawn_in(window, async move |this, cx| {
            let answered = answered.await;
            this.update(cx, |this, cx| {
                this.pending = None;
                cx.notify();
            })
            .ok();
            let said = match answered {
                // It is made, and you may be in already.
                Ok(reply) if reply.body["code"] == "not_saved" => {
                    this.update_in(cx, |_, window, cx| notify(window, cx, NOT_SAVED))
                        .ok();
                    cx.background_executor().timer(REPORT).await;
                    NO_ANSWER.to_owned()
                }
                Ok(reply) if reply.status == 200 => {
                    cx.background_executor().timer(REPORT).await;
                    NO_ANSWER.to_owned()
                }
                Ok(reply) if reply.body["code"] == "open_orders" && !sure => {
                    let text = open_orders(reply.body["open_orders"].as_u64(), &from);
                    this.update_in(cx, |this, window, cx| {
                        if this.choosing.take().is_none() {
                            return;
                        }
                        cx.notify();
                        let this = cx.entity();
                        let switch = move |window: &mut Window, cx: &mut App| {
                            this.update(cx, |this, cx| this.choose(to.clone(), true, window, cx));
                        };
                        let no = Answer::new("Don't switch", |_, _| {});
                        ask(text, no, Answer::new("Switch", switch), window, cx);
                    })
                    .ok();
                    return;
                }
                Ok(reply) => {
                    let why = reply.body["message"].as_str();
                    format!("Not changed: {}", why.unwrap_or("the engine refused"))
                }
                Err(AskError::NoAnswer) => NO_ANSWER.to_owned(),
                Err(AskError::NotConnected) => "Not changed: the engine is not connected".into(),
            };
            this.update_in(cx, |this, window, cx| {
                // Nobody waits for it any more.
                if this.choosing.take().is_some() {
                    cx.notify();
                    notify(window, cx, said);
                }
            })
            .ok();
        });
        self.pending = Some(id.clone());
        self.choosing = Some(id);
        cx.notify();
    }

    /// A choice is being made, or may still be.
    fn busy(&self) -> bool {
        self.choosing.is_some() || self.pending.is_some()
    }

    fn choice(
        &self,
        row: &BrokerRow,
        state: Option<&EngineState>,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let session = state.and_then(|state| state.session(&row.id));
        let out = session.filter(|&session| session != Session::LoggedIn);
        let name = state::title(&row.id, std::slice::from_ref(row));
        let name = match out {
            Some(session) => format!("{name}: {}", session.said()),
            None => name,
        };
        let about: SharedString = match out.and_then(|session| set_up(row, session)) {
            Some(how) => how.into(),
            None if row.id == PAPER => "Simulated orders, no broker involved".into(),
            None if row.sandbox => "The broker's test system, no real money".into(),
            None => format!("Orders go to {}", row.name).into(),
        };
        let chosen = state.and_then(EngineState::choice) == Some(&row.id);
        let part = |part: &str| SharedString::from(format!("{part}-{}", row.id));
        let muted = cx.theme().muted_foreground;
        let id = row.id.clone();
        Button::new(part("choose"))
            .accessibility_label(name.clone())
            .disabled(session != Some(Session::LoggedIn) || self.busy())
            .w_full()
            .h_auto()
            .p_3()
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .items_start()
                    .gap_1()
                    .child(
                        h_flex()
                            .w_full()
                            .justify_between()
                            .gap_2()
                            .child(name)
                            .when(chosen, |line| {
                                let mark = if self.again { "Now" } else { "Last time" };
                                line.child(
                                    div()
                                        .text_color(muted)
                                        .child(said_plain(part("mark"), mark)),
                                )
                            }),
                    )
                    .child(
                        div()
                            .w_full()
                            .whitespace_normal()
                            .text_color(muted)
                            .child(said_plain(part("about"), about)),
                    ),
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                this.choose(id.clone(), false, window, cx);
            }))
    }

    fn choices(&self, page: Div, cx: &Context<Self>) -> Div {
        let engine = engine::of(cx);
        let rows = engine.brokers().iter().filter(|row| row.orders);
        let choices: Vec<_> = rows
            .map(|row| self.choice(row, engine.state(), cx))
            .collect();
        let nothing = choices.is_empty();
        page.child(said_plain("start-title", "Where should orders go?"))
            .when(engine.unreadable(), |page| {
                page.child(said_plain("start-unreadable", OTHER_VERSION))
            })
            .when(nothing, |page| {
                page.child(said_plain("start-waiting", "Waiting for the engine"))
            })
            .children(choices)
            .when(self.again, |page| {
                page.child(self.leave("back", "Back", cx))
            })
    }

    fn offer(&self, page: Div, cx: &Context<Self>) -> Div {
        let how = source(cx).and_then(|(row, session)| set_up(row, session));
        let muted = cx.theme().muted_foreground;
        page.child(said_plain("start-title", "Live prices come from Nuvama"))
            .child(self.prices.clone())
            .children(how.map(|how| {
                div()
                    .text_color(muted)
                    .child(said_plain("start-set-up", how))
            }))
            .child(self.leave("continue", "Continue without live prices", cx))
    }

    fn leave(&self, id: &'static str, label: &'static str, cx: &Context<Self>) -> Div {
        let leave = cx.listener(|this, _, _, cx| this.go_in(cx));
        let button = Button::new(id).label(label).on_click(leave);
        // Leaving would not stop a choice: it could still be made later.
        h_flex().child(button.disabled(self.busy()))
    }
}

/// Where prices come from, and how you stand there.
fn source(cx: &App) -> Option<(&BrokerRow, Session)> {
    let engine = engine::of(cx);
    let row = state::source(engine.brokers())?;
    Some((row, engine.state()?.session(&row.id)?))
}

impl Render for Start {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = v_flex().mx_auto().w_full().max_w(px(560.)).p_4().gap_3();
        div()
            .id("start")
            .size_full()
            .overflow_y_scroll()
            .child(match self.offering {
                true => self.offer(page, cx),
                false => self.choices(page, cx),
            })
    }
}

fn open_orders(open: Option<u64>, at: &str) -> String {
    let them = "keep running there, but you won't see them here. Switch anyway?";
    match open {
        Some(1) => format!(
            "1 order is open at {at}. It keeps running there, but you won't see it here. Switch anyway?"
        ),
        Some(open) => format!("{open} orders are open at {at}. They {them}"),
        None => format!("Prism can't tell whether orders are open at {at}. Any that are {them}"),
    }
}
