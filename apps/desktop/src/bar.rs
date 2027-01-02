//! The bar at the top of the main window (docs/SPEC.md, Desktop app): the
//! engine, live prices, where orders go, the kill switch and the menu that adds
//! widgets.
//!
//! It shows only what the engine said. A click sends a request, and the bar
//! changes when the engine reports the change.

use std::rc::Rc;

use gpui_kit::base::h_flex;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogFooter, DialogId};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Selectable as _, Sizable as _,
    WindowExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, Context, Entity, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, Pixels, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, WeakEntity, Window, div, px,
};

use crate::charts::Sync;
use crate::engine::{self, Engine, EngineEvent};
use crate::kind::WidgetKind;
use crate::link::Status;
use crate::prices::Prices;
use crate::state::{self, BrokerRow, PAPER, Session, Tone};
use crate::workspace::Workspace;
use crate::{charts, icons, kill_switch};

/// Below this width the engine's status is its dot,
const ENGINE_TEXT: Pixels = px(1000.);
/// and below this "Add widget" is its icon.
pub const WIDGET_TEXT: Pixels = px(800.);

pub struct Bar {
    workspace: WeakEntity<Workspace>,
    /// You are past the start screen. On it, the bar has only the engine and
    /// the kill switch.
    inside: bool,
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
            inside: false,
            prices,
            _subscriptions: vec![
                cx.observe(&engine, |_, _, cx| cx.notify()),
                cx.subscribe_in(&engine, window, |this, engine, event, window, cx| {
                    let said = told(engine.read(cx), event);
                    // The start screen shows the sessions itself.
                    let shown = *event == EngineEvent::KillSwitchLost || this.inside;
                    if let Some(said) = said.filter(|_| shown) {
                        notify(window, cx, said);
                    }
                }),
            ],
        }
    }

    pub fn set_inside(&mut self, inside: bool, cx: &mut Context<Self>) {
        self.inside = inside;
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

    /// Where orders go, and the way back to the start screen.
    fn mode(&self, engine: &Engine, cx: &App) -> impl IntoElement + use<> {
        let mode = state::mode(engine.state(), engine.brokers());
        let theme = cx.theme();
        let colour = match mode.tone {
            Tone::Normal => theme.foreground,
            Tone::Unknown => theme.muted_foreground,
            Tone::Warning => theme.warning,
            Tone::Danger => theme.danger,
        };
        let workspace = self.workspace.clone();
        let switch = Button::new("switch")
            .label("Switch")
            .xsmall()
            .flex_none()
            .disabled(mode.locked)
            .on_click(move |_, _, cx| {
                workspace.update(cx, |this, cx| this.switch(cx)).ok();
            });
        let text = div()
            .text_color(colour)
            .child(said_plain("mode", mode.text));
        h_flex().flex_none().gap_2().child(text).child(switch)
    }

    /// What the charts have in common, as in OpenAlgo.
    fn sync(&self, cx: &App) -> impl IntoElement + use<> {
        let (now, several) = (charts::sync(cx), charts::several(cx));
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
        let tip = match (several, on.is_empty()) {
            (false, _) => "Chart sync needs more than one chart".into(),
            (true, true) => "Chart sync is off".into(),
            (true, false) => format!("Same in every chart: {}", on.join(", ")),
        };
        let workspace = self.workspace.clone();
        Button::new("chart-sync")
            .icon(Icon::empty().path(icons::LINK))
            .accessibility_label("Chart sync")
            .tooltip(tip)
            .small()
            .flex_none()
            .selected(!on.is_empty() && several)
            .disabled(!several)
            .dropdown_menu(move |menu, _, _| {
                let menu = menu.label("Same in every chart");
                kinds.into_iter().fold(menu, |menu, (title, on, turned)| {
                    let workspace = workspace.clone();
                    let item = PopupMenuItem::new(title).checked(on);
                    menu.item(item.on_click(move |_, _, cx| {
                        workspace
                            .update(cx, |this, cx| this.set_sync(turned, cx))
                            .ok();
                    }))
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
        // Without the rest there is always room.
        let engine_part = self.engine(engine_text || !self.inside, &the, cx);
        let engine = the.read(cx);
        let mode = self.inside.then(|| self.mode(engine, cx));
        let kill_switch = kill_switch_button(engine);
        let sync = self.inside.then(|| self.sync(cx));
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
            .when(self.inside, |bar| bar.child(self.prices.clone()))
            .child(div().flex_1())
            .children(mode)
            .children(sync)
            .child(kill_switch)
            .when(self.inside, |bar| bar.child(self.add_widget(widget_text)))
    }
}

/// One click turns it on. Turning it off lets orders through again, so that
/// is asked about first.
fn kill_switch_button(engine: &Engine) -> impl IntoElement + use<> {
    let state = engine.state();
    let button = Button::new("kill-switch").small().flex_none();
    if let Some(state) = state.filter(|state| state.halted) {
        let halts = state.halts;
        return button
            .label("Kill switch on")
            .danger()
            .on_click(move |_, window, cx| {
                let off = move |window: &mut Window, cx: &mut App| {
                    kill_switch::turn_off(halts, window.window_handle(), cx);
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
        .disabled(state.is_none())
        .on_click(|_, window, cx| kill_switch::turn_on(window.window_handle(), cx))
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
pub fn said_plain(id: impl Into<gpui_kit::ElementId>, text: impl Into<SharedString>) -> AnyElement {
    let text = text.into();
    let part = div().id(id);
    #[cfg(test)]
    let part = gpui_kit::TestSupportExt::test_support(part);
    part.text_sm()
        .aria_label(text.clone())
        .child(text)
        .into_any_element()
}

/// How to get a broker logged in that has no login page, or no keys. The app
/// can't take them yet (P-42).
pub fn set_up(row: &BrokerRow, session: Session) -> Option<String> {
    let secrets: &[&str] = match (row.id.as_str(), session) {
        ("nuvama", Session::NotSetUp) => &["api_key", "api_secret"],
        ("dhan_sandbox", Session::NotSetUp) => &["client_id", "access_token"],
        ("dhan_sandbox", Session::Expired) => &["access_token"],
        _ => return None,
    };
    let secrets = secrets.iter();
    let commands = secrets.map(|name| format!("`prism-engine secrets set {}.{name}`", row.id));
    let commands = commands.collect::<Vec<_>>().join(" and ");
    Some(format!("Run {commands}, then start the engine again"))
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
            } else {
                let state = engine.state().filter(|state| state.choice() == Some(id))?;
                let now = match state.orders_to == PAPER {
                    true => "orders go to paper trading",
                    false => "orders to it are refused",
                };
                format!("{name}'s token has expired: {now}")
            }
        }
    };
    Some(said)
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

/// Says it in `window`, or in any other if that one is closed by now.
pub fn notify_anywhere(window: AnyWindowHandle, cx: &mut App, text: String) {
    for window in std::iter::once(window).chain(cx.windows()) {
        let text = text.clone();
        let told = window.update(cx, |_, window, cx| notify(window, cx, text));
        if told.is_ok() {
            return;
        }
    }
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
