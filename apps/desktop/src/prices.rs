//! Whether there are live prices, and the login that brings them (docs/SPEC.md,
//! The bar; Guided login). They come from the data source, Nuvama in the MVP,
//! which is no broker you choose. The start screen and the bar each draw this.

use gpui_kit::base::h_flex;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::DialogId;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, WindowExt as _};
use gpui_kit::{
    App, AppContext as _, ClickEvent, Context, Div, Entity, IntoElement, ParentElement as _,
    Render, Styled as _, Subscription, Window,
};

use crate::bar::{Answer, Shown, WIDGET_TEXT, ask, notify, said, said_plain, set_up};
use crate::engine;
use crate::login::{Login, LoginEvent, LoginState};
use crate::state::{self, Session};

pub struct Prices {
    login: Entity<Login>,
    /// The question about an account, open or answered.
    asking: Option<DialogId>,
    _subscriptions: [Subscription; 3],
}

impl Prices {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let login = cx.new(|_| Login::new());
        Self {
            asking: None,
            _subscriptions: [
                cx.observe(&engine::the(cx), |_, _, cx| cx.notify()),
                cx.observe_in(&login, window, |this, login, window, cx| {
                    // The question goes with its login.
                    if !matches!(login.read(cx).state(), LoginState::Confirm { .. }) {
                        this.close_question(window, cx);
                    }
                    cx.notify();
                }),
                cx.subscribe_in(&login, window, |this, _, event, window, cx| match event {
                    LoginEvent::Said(text) => notify(window, cx, text.clone()),
                    LoginEvent::Asks => this.ask_account(window, cx),
                }),
            ],
            login,
        }
    }

    fn close_question(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(open) = self.asking.take() {
            window.close_dialog_by_id(open, cx);
        }
    }

    /// Asks whether to use the account Nuvama logged in.
    fn ask_account(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_question(window, cx);
        let LoginState::Confirm {
            account, stored, ..
        } = self.login.read(cx).state().clone()
        else {
            return;
        };
        let last = match stored {
            Some(stored) => format!("The last one was {stored}."),
            None => "It is the first one.".into(),
        };
        let text = format!("Use Nuvama account {account}? {last}");
        // Each answer is about the account in its question.
        let answer = |label, accept| {
            let (login, account) = (self.login.clone(), account.clone());
            Answer::new(label, move |_, cx| {
                login.update(cx, |login, cx| login.answer(&account, accept, cx));
            })
        };
        let (no, yes) = (answer("Don't use", false), answer("Use", true));
        self.asking = Some(ask(text, no, yes, window, cx));
    }

    /// What you can do about a login that is under way.
    fn under_way(&self, shown: Div, cx: &Context<Self>) -> Div {
        let small = |id: &'static str, label: &'static str| {
            Button::new(id).label(label).xsmall().flex_none()
        };
        let waiting = || said_plain("login-waiting", "Waiting for login");
        match self.login.read(cx).state() {
            LoginState::Idle => shown,
            LoginState::Starting => shown.child(waiting()),
            LoginState::Waiting { .. } => {
                let (again, cancel) = (self.login.clone(), self.login.clone());
                shown
                    .child(waiting())
                    .child(
                        small("open-login", "Open page again").on_click(move |_, _, cx| {
                            again.update(cx, |login, cx| login.open_again(cx));
                        }),
                    )
                    .child(small("cancel-login", "Cancel").on_click(move |_, _, cx| {
                        cancel.update(cx, |login, cx| login.cancel(cx));
                    }))
            }
            LoginState::Confirm { .. } => shown.child(
                small("confirm-account", "Confirm account")
                    .on_click(cx.listener(|this, _, window, cx| this.ask_account(window, cx))),
            ),
        }
    }
}

impl Render for Prices {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let engine = engine::the(cx);
        let engine = engine.read(cx);
        let source = state::source(engine.brokers());
        let known = source.zip(engine.state());
        let known = known.and_then(|(row, state)| Some((row, state.session(&row.id)?)));
        let theme = cx.theme();
        let shown = h_flex().flex_none().gap_2();
        let under_way = *self.login.read(cx).state() != LoginState::Idle;
        // The login's own words and buttons need the room more.
        let short = under_way && window.viewport_size().width < WIDGET_TEXT;
        let part = |colour, text: &str, hint| {
            let how = if short { Shown::Dot } else { Shown::Whole };
            said("prices", colour, text.into(), how, hint)
        };
        let Some((row, session)) = known else {
            return shown.child(part(theme.muted_foreground, "Live prices unknown", None));
        };
        let part = match session {
            Session::LoggedIn => part(
                theme.success,
                "Live prices",
                Some(format!("From {}", row.name)),
            ),
            Session::Expired => part(
                theme.danger,
                "No live prices",
                Some(format!("The {} login has expired", row.name)),
            ),
            Session::NotSetUp => part(
                theme.muted_foreground,
                "No live prices",
                set_up(row, session),
            ),
        };
        if under_way {
            return self.under_way(shown.child(part), cx);
        }
        let login = self.login.clone();
        let start = move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
            login.update(cx, |login, cx| login.start(cx));
        };
        match session {
            Session::NotSetUp => shown.child(part),
            Session::Expired => shown.child(part).child(
                Button::new("log-in")
                    .label("Log in")
                    .accessibility_label(format!("Log in to {}", row.name))
                    .xsmall()
                    .flex_none()
                    .on_click(start),
            ),
            // Again, to change the account.
            Session::LoggedIn => {
                let again = format!("Log in to {} again", row.name);
                shown.child(
                    Button::new("login-menu")
                        .ghost()
                        .small()
                        .flex_none()
                        .child(part)
                        .dropdown_menu(move |menu, _, _| {
                            menu.item(PopupMenuItem::new(again.clone()).on_click(start.clone()))
                        }),
                )
            }
        }
    }
}
