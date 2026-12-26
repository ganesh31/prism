//! The start screen (docs/SPEC.md, Desktop app): each time the app opens you
//! choose where orders go, and the widgets then show only that. Switch in the
//! bar leads back here.
//!
//! You go in when the engine reports the choice, not on the click.

use std::time::Duration;

use gpui_kit::base::{h_flex, v_flex};
use gpui_kit::component::button::Button;
use gpui_kit::component::{ActiveTheme as _, Disableable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, Context, EventEmitter, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, div,
    px,
};
use reqwest::Method;
use serde_json::json;

use crate::bar::{Answer, ask, notify, said_plain, set_up};
use crate::engine;
use crate::link::AskError;
use crate::state::{self, BrokerRow, EngineState, PAPER, Session};

/// The engine may hold a switch back for over 10 s.
const WAIT: Duration = Duration::from_secs(20);
/// After a yes, its next status should have the choice within a second.
const REPORT: Duration = Duration::from_secs(5);
const NO_ANSWER: &str = "No answer from the engine: choose again";

pub enum StartEvent {
    /// To the workspace: the choice is made, or stays as it was.
    GoIn,
}

pub struct Start {
    /// You came back with Switch, and can leave again.
    again: bool,
    choosing: Option<Choosing>,
    _engine: Subscription,
}

/// A choice the engine has not reported yet.
struct Choosing {
    id: String,
    _task: Task<()>,
}

impl EventEmitter<StartEvent> for Start {}

impl Start {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            again: false,
            choosing: None,
            _engine: cx.observe(&engine::the(cx), |this, _, cx| this.look(cx)),
        }
    }

    /// Asks again, after Switch.
    pub fn again(&mut self, cx: &mut Context<Self>) {
        (self.again, self.choosing) = (true, None);
        cx.notify();
    }

    /// Goes in if the engine now reports the choice.
    fn look(&mut self, cx: &mut Context<Self>) {
        cx.notify();
        let Some(Choosing { id, .. }) = &self.choosing else {
            return;
        };
        let engine = engine::the(cx);
        match engine.read(cx).state() {
            Some(state) if state.uses(id) => self.go_in(cx),
            // Still waiting for it.
            Some(state) if state.session(id) == Some(Session::LoggedIn) => {}
            // The engine is gone, or the broker's session is.
            _ => self.choosing = None,
        }
    }

    fn go_in(&mut self, cx: &mut Context<Self>) {
        self.choosing = None;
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
            return self.go_in(cx);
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
        let task = cx.spawn_in(window, async move |this, cx| {
            let answered = answered.await;
            let said = match answered {
                Ok(reply) if reply.status == 200 => {
                    cx.background_executor().timer(REPORT).await;
                    NO_ANSWER.to_owned()
                }
                Ok(reply) if reply.body["code"] == "open_orders" && !sure => {
                    let text = open_orders(reply.body["open_orders"].as_u64(), &from);
                    this.update_in(cx, |this, window, cx| {
                        this.choosing = None;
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
                this.choosing = None;
                cx.notify();
                notify(window, cx, said);
            })
            .ok();
        });
        self.choosing = Some(Choosing { id, _task: task });
        cx.notify();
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
            .disabled(session != Some(Session::LoggedIn) || self.choosing.is_some())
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
}

impl Render for Start {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let engine = engine::the(cx);
        let engine = engine.read(cx);
        let rows = engine.brokers().iter().filter(|row| row.orders);
        let choices: Vec<_> = rows
            .map(|row| self.choice(row, engine.state(), cx))
            .collect();
        let nothing = choices.is_empty();
        div().id("start").size_full().overflow_y_scroll().child(
            v_flex()
                .mx_auto()
                .w_full()
                .max_w(px(480.))
                .p_4()
                .gap_3()
                .child(said_plain("start-title", "Where should orders go?"))
                .when(nothing, |page| {
                    page.child(said_plain("start-waiting", "Waiting for the engine"))
                })
                .children(choices)
                .when(self.again, |page| {
                    page.child(
                        h_flex().child(
                            Button::new("back")
                                .label("Back")
                                .on_click(cx.listener(|this, _, _, cx| this.go_in(cx))),
                        ),
                    )
                }),
        )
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
