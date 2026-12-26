//! The bar at the top of the main window (docs/SPEC.md, Desktop app): the
//! engine, live prices, the mode and the menu that adds widgets.
//!
//! It shows only what the engine said. A click sends a request, and the bar
//! changes when the engine reports the change.

use std::rc::Rc;
use std::time::Duration;

use gpui_kit::base::h_flex;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogFooter, DialogId};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, WindowExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Context, Entity, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, Pixels, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Task, WeakEntity, Window, div, px,
};
use reqwest::Method;
use serde_json::{Value, json};

use crate::engine::{self, Engine, EngineEvent};
use crate::kill_switch;
use crate::kind::WidgetKind;
use crate::link::{AskError, Status};
use crate::prices::Prices;
use crate::state::{self, BrokerRow, Session, Tone};
use crate::workspace::Workspace;

/// The engine may hold a switch back for over 10 s.
const SWITCH_WAIT: Duration = Duration::from_secs(20);
/// Below this width the engine's status is its dot,
const ENGINE_TEXT: Pixels = px(1000.);
/// and below this "Add widget" is its icon.
pub const WIDGET_TEXT: Pixels = px(800.);

pub struct Bar {
    workspace: WeakEntity<Workspace>,
    /// A change of mode the engine has not answered.
    switching: Option<Task<()>>,
    prices: Entity<Prices>,
    _subscriptions: Vec<Subscription>,
}

impl Bar {
    pub fn new(
        workspace: WeakEntity<Workspace>,
        prices: Entity<Prices>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let engine = engine::the(cx);
        Self {
            workspace,
            switching: None,
            prices,
            _subscriptions: vec![
                cx.observe(&engine, |_, _, cx| cx.notify()),
                cx.subscribe_in(&engine, window, |_, engine, event, window, cx| {
                    if let Some(said) = told(engine.read(cx), event) {
                        notify(window, cx, said);
                    }
                }),
            ],
        }
    }

    /// Asks the engine to send orders elsewhere. It refuses while orders are
    /// open, and then you are asked.
    fn switch(&mut self, to: Value, sure: bool, window: &mut Window, cx: &mut Context<Self>) {
        let engine = engine::the(cx);
        let engine = engine.read(cx);
        let Some(from) = engine.state().map(|state| state.orders_to.clone()) else {
            return notify(window, cx, "Mode not changed: the engine is not connected");
        };
        let from = state::name(&from, engine.brokers()).to_owned();
        let mut body = json!({ "broker": to });
        if sure {
            body["confirm"] = json!(true);
        }
        let answered = engine.ask(Method::PUT, "/api/v1/settings", Some(body), SWITCH_WAIT);
        self.switching = Some(cx.spawn_in(window, async move |this, cx| {
            let answered = answered.await;
            this.update_in(cx, |this, window, cx| {
                this.switching = None;
                cx.notify();
                match answered {
                    Ok(reply) if reply.status == 200 => {}
                    Ok(reply) if reply.body["code"] == "open_orders" && !sure => {
                        let text = open_orders(reply.body["open_orders"].as_u64(), &from);
                        let this = cx.entity();
                        let switch = move |window: &mut Window, cx: &mut App| {
                            this.update(cx, |this, cx| this.switch(to.clone(), true, window, cx));
                        };
                        let no = Answer::new("Don't switch", |_, _| {});
                        ask(text, no, Answer::new("Switch", switch), window, cx);
                    }
                    Ok(reply) => {
                        let why = reply.body["message"]
                            .as_str()
                            .unwrap_or("the engine refused");
                        notify(window, cx, format!("Mode not changed: {why}"));
                    }
                    Err(AskError::NoAnswer) => {
                        notify(window, cx, "No answer from the engine: check the mode");
                    }
                    Err(AskError::NotConnected) => {
                        notify(window, cx, "Mode not changed: the engine is not connected");
                    }
                }
            })
            .ok();
        }));
        cx.notify();
    }

    /// How the engine stands, and a button to start one that is not running.
    fn engine(&self, wide: bool, engine: &Entity<Engine>, cx: &App) -> AnyElement {
        let status = engine.read(cx).status().clone();
        let theme = cx.theme();
        let (colour, text) = match &status {
            Status::Starting => (theme.warning, "Engine starting".to_owned()),
            Status::Connected => (theme.success, "Engine connected".into()),
            Status::Reconnecting => (theme.warning, "Reconnecting".into()),
            Status::NotRunning(why) => (theme.danger, format!("Engine not running: {why}")),
        };
        let stopped = matches!(status, Status::NotRunning(_));
        let shown = if wide || stopped {
            Shown::Whole
        } else {
            Shown::Dot
        };
        h_flex()
            .gap_2()
            .map(|part| match stopped {
                // The reason may be long. It gives way, the button doesn't.
                true => part.flex_1().min_w(px(80.)),
                false => part.flex_none(),
            })
            .child(said("engine-status", colour, text, shown, None))
            .when(stopped, |part| {
                let engine = engine.clone();
                part.child(
                    Button::new("start-engine")
                        .label("Start")
                        .accessibility_label("Start the engine")
                        .xsmall()
                        .flex_none()
                        .on_click(move |_, _, cx| engine.read(cx).start()),
                )
            })
            .into_any_element()
    }

    /// Where orders go, and the menu to change it.
    fn mode(&self, engine: &Engine, cx: &Context<Self>) -> impl IntoElement + use<> {
        let mode = state::mode(engine.state(), engine.brokers());
        let this = cx.weak_entity();
        Button::new("mode")
            .label(mode.text.clone())
            .accessibility_label(mode.text)
            .small()
            .flex_none()
            .dropdown_caret(!mode.locked)
            .map(|button| match mode.tone {
                Tone::Normal | Tone::Unknown => button,
                Tone::Warning => button.warning(),
                Tone::Danger => button.danger(),
            })
            .when(engine.state().is_some_and(|state| state.replaying), |b| {
                b.tooltip("Stop the replay to change this")
            })
            .disabled(mode.locked || self.switching.is_some())
            .dropdown_menu(move |menu, _, cx| {
                let engine = engine::the(cx);
                let engine = engine.read(cx);
                let Some(state) = engine.state() else {
                    return menu;
                };
                let brokers = engine.brokers().iter().filter(|row| row.orders);
                brokers.fold(menu, |menu, row| {
                    let paper = row.id == state::PAPER;
                    // At paper for want of a broker, paper is not yet chosen.
                    let chosen = state.orders_to == row.id
                        && (!paper || state.paper_mode || state.active.is_none());
                    let session = state.session(&row.id);
                    let text = match session {
                        Some(Session::LoggedIn) => row.name.clone(),
                        Some(session) => format!("{}: {}", row.name, session.said()),
                        None => format!("{}: unknown", row.name),
                    };
                    let to = match paper {
                        true => json!({ "paper_mode": true }),
                        false => json!({ "active": row.id, "paper_mode": false }),
                    };
                    let this = this.clone();
                    menu.item(
                        PopupMenuItem::new(text)
                            .checked(chosen)
                            .disabled(session != Some(Session::LoggedIn))
                            .on_click(move |_, window, cx| {
                                if !chosen {
                                    let to = to.clone();
                                    this.update(cx, |this, cx| this.switch(to, false, window, cx))
                                        .ok();
                                }
                            }),
                    )
                })
            })
    }

    fn add_widget(&self, wide: bool) -> impl IntoElement {
        let workspace = self.workspace.clone();
        Button::new("add-widget")
            .icon(IconName::Plus)
            .accessibility_label("Add widget")
            .map(|button| match wide {
                true => button.label("Add widget"),
                false => button.tooltip("Add widget"),
            })
            .small()
            .flex_none()
            .dropdown_menu(move |menu, _, _| {
                let menu = WidgetKind::ALL.into_iter().fold(menu, |menu, kind| {
                    let workspace = workspace.clone();
                    menu.item(
                        PopupMenuItem::new(kind.title()).on_click(move |_, window, cx| {
                            workspace
                                .update(cx, |this, cx| this.add(kind, window, cx))
                                .ok();
                        }),
                    )
                });
                let workspace = workspace.clone();
                menu.separator()
                    .item(
                        PopupMenuItem::new("Reset layout").on_click(move |_, window, cx| {
                            workspace.update(cx, |this, cx| this.reset(window, cx)).ok();
                        }),
                    )
            })
    }
}

impl Render for Bar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let width = window.viewport_size().width;
        let (engine_text, widget_text) = (width >= ENGINE_TEXT, width >= WIDGET_TEXT);
        let the = engine::the(cx);
        let engine_part = self.engine(engine_text, &the, cx);
        let engine = the.read(cx);
        let mode = self.mode(engine, cx);
        let kill_switch = kill_switch_button(engine);
        h_flex()
            .w_full()
            // The last resort: a second row, before anything is hidden.
            .flex_wrap()
            .px_3()
            .py_1()
            .gap_x_4()
            .gap_y_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(engine_part)
            .child(self.prices.clone())
            .child(div().flex_1())
            .child(mode)
            .child(kill_switch)
            .child(self.add_widget(widget_text))
    }
}

/// One click turns it on. Turning it off lets orders through again, so that
/// is asked about first.
fn kill_switch_button(engine: &Engine) -> impl IntoElement + use<> {
    let halted = engine.state().map(|state| state.halted);
    let button = Button::new("kill-switch").small().flex_none();
    if halted == Some(true) {
        return button
            .label("Kill switch on")
            .danger()
            .on_click(|_, window, cx| {
                let off = |window: &mut Window, cx: &mut App| {
                    kill_switch::turn(false, window.window_handle(), cx);
                };
                ask(
                    "Turn the kill switch off? New orders and changes will go through again.",
                    Answer::new("Keep on", |_, _| {}),
                    Answer::new("Turn off", off),
                    window,
                    cx,
                );
            });
    }
    button
        .label("Kill switch")
        .tooltip("Block new orders and changes")
        .disabled(halted.is_none())
        .on_click(|_, window, cx| kill_switch::turn(true, window.window_handle(), cx))
}

/// How much of a status the bar has room for. The tooltip has all of it.
pub enum Shown {
    Whole,
    Dot,
}

/// A dot and a text. `hint` goes under the text in the tooltip.
pub fn said(
    id: impl Into<gpui_kit::ElementId>,
    colour: Hsla,
    text: String,
    shown: Shown,
    hint: Option<String>,
) -> AnyElement {
    let whole = match hint {
        Some(hint) => format!("{text}\n{hint}"),
        None => text.clone(),
    };
    let part = h_flex().id(id);
    #[cfg(test)]
    let part = gpui_kit::TestSupportExt::test_support(part);
    let dot = div().flex_none().size_2().rounded_full().bg(colour);
    let part = part.min_w_0().gap_2().text_sm().aria_label(text.clone());
    part.child(dot)
        .map(|part| match shown {
            Shown::Whole => part.child(div().min_w_0().truncate().child(text)),
            Shown::Dot => part.flex_none(),
        })
        .tooltip(move |window, cx| Tooltip::new(whole.clone()).build(window, cx))
        .into_any_element()
}

/// A text that tests can find.
pub fn said_plain(id: &'static str, text: &'static str) -> AnyElement {
    let part = div().id(id);
    #[cfg(test)]
    let part = gpui_kit::TestSupportExt::test_support(part);
    part.text_sm()
        .aria_label(text)
        .child(text)
        .into_any_element()
}

/// How to set up a broker. The app can't take its keys yet (P-42).
pub fn set_up(row: &BrokerRow, session: Session) -> Option<String> {
    let (one, two) = match row.id.as_str() {
        "nuvama" => ("api_key", "api_secret"),
        "dhan_sandbox" => ("client_id", "access_token"),
        _ => return None,
    };
    let id = &row.id;
    (session == Session::NotSetUp).then(|| {
        format!(
            "Run `prism-engine secrets set {id}.{one}` and `prism-engine secrets set {id}.{two}`, then start the engine again"
        )
    })
}

/// What to say about an event, if it is about something you use.
fn told(engine: &Engine, event: &EngineEvent) -> Option<String> {
    let said = match event {
        EngineEvent::KillSwitchLost => {
            "The kill switch is off now; it was on before the connection was lost".into()
        }
        EngineEvent::SessionEnded { id } => {
            let brokers = engine.brokers();
            let name = state::name(id, brokers);
            if state::source(brokers).is_some_and(|row| row.id == *id) {
                format!("{name} has logged you out: log in again from the bar")
            } else if engine.state().and_then(|state| state.choice()) == Some(id) {
                format!("{name}'s token has expired: orders to it are refused")
            } else {
                return None;
            }
        }
    };
    Some(said)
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

/// Says that something needs a look. Stays until it is closed.
pub fn notify(window: &mut Window, cx: &mut App, text: impl Into<SharedString>) {
    struct Note;
    let text = text.into();
    let key = text.clone();
    let note = Notification::new()
        // The same words again replace the first.
        .id1::<Note>(key)
        .with_type(gpui_kit::component::notification::NotificationType::Warning)
        .autohide(false)
        .content(move |_, _, _| {
            let note = div().id("note");
            #[cfg(test)]
            let note = gpui_kit::TestSupportExt::test_support(note);
            let note = note.text_sm().aria_label(text.clone());
            note.child(text.clone()).into_any_element()
        });
    window.push_notification(note, cx);
}

type Then = Rc<dyn Fn(&mut Window, &mut App)>;

/// One of the two answers to a question.
pub struct Answer {
    label: &'static str,
    then: Then,
}

impl Answer {
    pub fn new(label: &'static str, then: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        let then = Rc::new(then);
        Self { label, then }
    }
}

/// Asks a question in this window. Enter and Escape close it without either
/// answer, so a key meant for something else decides nothing.
pub fn ask(
    text: impl Into<SharedString>,
    no: Answer,
    yes: Answer,
    window: &mut Window,
    cx: &mut App,
) -> DialogId {
    let text = text.into();
    // The kit focuses the first control, and Enter would then press it.
    let focus = cx.focus_handle().tab_stop(true);
    window.open_dialog(cx, move |dialog, _, _| {
        let button = |id: &'static str, answer: &Answer| {
            let then = answer.then.clone();
            Button::new(id)
                .label(answer.label)
                .on_click(move |_, window, cx| {
                    window.close_dialog(cx);
                    then(window, cx);
                })
        };
        let question = div().id("question");
        #[cfg(test)]
        let question = gpui_kit::TestSupportExt::test_support(question);
        dialog
            .close_button(false)
            .child(
                question
                    .track_focus(&focus)
                    .aria_label(text.clone())
                    .child(text.clone()),
            )
            .footer(
                DialogFooter::new()
                    .child(button("answer-no", &no))
                    .child(button("answer-yes", &yes).primary()),
            )
    })
}
