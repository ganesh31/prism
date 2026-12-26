//! One login to Nuvama, from the click to the stored session (docs/SPEC.md,
//! Broker login and secrets). You log in in the browser; the engine takes the
//! redirect, and this asks it each second how the login is going.

use std::time::Duration;

use gpui_kit::{Context, EventEmitter, Task};
use reqwest::Method;
use serde_json::{Value, json};

use crate::engine;
use crate::link::{Answered, AskError};

const PATH: &str = "/api/v1/login/nuvama";
const POLL: Duration = Duration::from_secs(1);
const WAIT: Duration = Duration::from_secs(5);

#[derive(Clone, PartialEq)]
pub enum LoginState {
    Idle,
    /// The engine has not named the page yet.
    Starting,
    /// You are logging in in the browser.
    Waiting {
        id: u64,
        url: String,
    },
    /// Nuvama logged in an account other than the last one.
    Confirm {
        id: u64,
        url: String,
        account: String,
        stored: Option<String>,
    },
}

/// Without the page's address, which holds the broker's API key.
impl std::fmt::Debug for LoginState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Idle => f.write_str("Idle"),
            Self::Starting => f.write_str("Starting"),
            Self::Waiting { id, .. } => write!(f, "Waiting({id})"),
            Self::Confirm { id, .. } => write!(f, "Confirm({id})"),
        }
    }
}

pub enum LoginEvent {
    /// Something went wrong, in these words.
    Said(String),
    /// There is an account to ask about, not asked about before.
    Asks,
}

pub struct Login {
    state: LoginState,
    /// The one request or wait under way.
    task: Option<Task<()>>,
}

impl EventEmitter<LoginEvent> for Login {}

impl Login {
    pub fn new() -> Self {
        Self {
            state: LoginState::Idle,
            task: None,
        }
    }

    pub fn state(&self) -> &LoginState {
        &self.state
    }

    /// Opens Nuvama's login page and follows the login.
    pub fn start(&mut self, cx: &mut Context<Self>) {
        if self.state != LoginState::Idle {
            return;
        }
        self.set(LoginState::Starting, cx);
        self.ask(Method::POST, PATH, None, cx, |this, answered, cx| {
            let page = checked(answered).and_then(|body| {
                let url = body["login_url"].as_str().unwrap_or_default();
                // Whatever the engine says, only a web page is opened.
                match (body["login_id"].as_u64(), url.starts_with("https://")) {
                    (Some(id), true) => Ok((id, url.to_owned())),
                    _ => Err(Refused::new("the engine gave no login page")),
                }
            });
            match page {
                Ok((id, url)) => {
                    cx.open_url(&url);
                    this.set(LoginState::Waiting { id, url }, cx);
                    this.follow(cx);
                }
                Err(why) => this.end(Some(why), cx),
            }
        });
    }

    pub fn open_again(&self, cx: &mut Context<Self>) {
        if let LoginState::Waiting { url, .. } = &self.state {
            cx.open_url(url);
        }
    }

    /// Ends the login, so a page still open can't finish it.
    pub fn cancel(&mut self, cx: &mut Context<Self>) {
        self.confirm("", false, cx, |this, answered, cx| match answered {
            Ok(_) => this.end(None, cx),
            Err(why) if why.code == "login_ended" => this.end(None, cx),
            Err(why) => {
                let said = format!("The login is not cancelled: {}", why.message);
                cx.emit(LoginEvent::Said(said));
                this.follow(cx);
            }
        });
    }

    /// Your answer about `account`, the one you were shown.
    pub fn answer(&mut self, account: &str, accept: bool, cx: &mut Context<Self>) {
        self.confirm(account, accept, cx, |this, answered, cx| match answered {
            Ok(_) => this.end(None, cx),
            Err(why) if why.code == "login_ended" => this.end(Some(why), cx),
            Err(why) => {
                if why.code == "login_changed" {
                    // The next look finds the other account, and asks.
                    if let LoginState::Confirm { id, url, .. } = this.state.clone() {
                        this.set(LoginState::Waiting { id, url }, cx);
                    }
                } else {
                    cx.emit(LoginEvent::Said(why.not_logged_in()));
                }
                this.follow(cx);
            }
        });
    }

    fn confirm(
        &mut self,
        account: &str,
        accept: bool,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, Result<Value, Refused>, &mut Context<Self>) + 'static,
    ) {
        let Some(id) = self.id() else { return };
        let body = json!({ "login_id": id, "account_id": account, "accept": accept });
        let path = format!("{PATH}/confirm");
        self.ask(Method::POST, &path, Some(body), cx, |this, answered, cx| {
            then(this, checked(answered), cx);
        });
    }

    /// Asks each second how the login is going, until it ends.
    fn follow(&mut self, cx: &mut Context<Self>) {
        self.task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(POLL).await;
                let Ok(Some(answered)) = this.update(cx, |this, cx| {
                    let path = format!("{PATH}?login_id={}", this.id()?);
                    Some(engine::the(cx).read(cx).ask(Method::GET, &path, None, WAIT))
                }) else {
                    return;
                };
                let answered = answered.await;
                let more = this.update(cx, |this, cx| this.heard(answered, cx));
                if !more.unwrap_or(false) {
                    return;
                }
            }
        }));
    }

    /// How the login is going. Says whether to ask again.
    fn heard(&mut self, answered: Answered, cx: &mut Context<Self>) -> bool {
        // The engine keeps the login meanwhile.
        if answered.is_err() {
            return true;
        }
        let body = match checked(answered) {
            Ok(body) => body,
            Err(why) => {
                self.end(Some(why), cx);
                return false;
            }
        };
        let (LoginState::Waiting { id, url } | LoginState::Confirm { id, url, .. }) =
            self.state.clone()
        else {
            return false;
        };
        let next = match (body["login"].as_str(), body["account_id"].as_str()) {
            (Some("done"), _) => {
                self.end(None, cx);
                return false;
            }
            (Some("confirm"), Some(account)) => LoginState::Confirm {
                id,
                url,
                account: account.to_owned(),
                stored: body["stored_account_id"].as_str().map(str::to_owned),
            },
            _ => LoginState::Waiting { id, url },
        };
        if self.state != next {
            let asks = matches!(next, LoginState::Confirm { .. });
            self.set(next, cx);
            if asks {
                cx.emit(LoginEvent::Asks);
            }
        }
        true
    }

    fn id(&self) -> Option<u64> {
        match self.state {
            LoginState::Waiting { id, .. } | LoginState::Confirm { id, .. } => Some(id),
            LoginState::Idle | LoginState::Starting => None,
        }
    }

    fn set(&mut self, state: LoginState, cx: &mut Context<Self>) {
        self.state = state;
        cx.notify();
    }

    fn end(&mut self, why: Option<Refused>, cx: &mut Context<Self>) {
        if let Some(why) = why {
            cx.emit(LoginEvent::Said(why.not_logged_in()));
        }
        self.set(LoginState::Idle, cx);
    }

    /// Sends a request in place of whatever was under way.
    fn ask(
        &mut self,
        method: Method,
        path: &str,
        body: Option<Value>,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, Answered, &mut Context<Self>) + 'static,
    ) {
        let engine = engine::the(cx);
        let answered = engine.read(cx).ask(method, path, body, WAIT);
        self.task = Some(cx.spawn(async move |this, cx| {
            let answered = answered.await;
            this.update(cx, |this, cx| then(this, answered, cx)).ok();
        }));
    }
}

/// Why something was not done.
struct Refused {
    /// The engine's code, or nothing.
    code: String,
    message: String,
}

impl Refused {
    fn new(message: &str) -> Self {
        Self {
            code: String::new(),
            message: message.to_owned(),
        }
    }

    fn not_logged_in(&self) -> String {
        format!("Not logged in: {}", self.message)
    }
}

/// The body of a success.
fn checked(answered: Answered) -> Result<Value, Refused> {
    match answered {
        Ok(reply) if reply.status == 200 => Ok(reply.body),
        Ok(reply) => Err(Refused {
            code: reply.body["code"].as_str().unwrap_or_default().to_owned(),
            message: reply.body["message"]
                .as_str()
                .unwrap_or("the engine refused")
                .to_owned(),
        }),
        Err(AskError::NoAnswer) => Err(Refused::new("no answer from the engine")),
        Err(AskError::NotConnected) => Err(Refused::new("the engine is not connected")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::Reply;

    #[test]
    fn the_login_page_is_not_in_debug_output() {
        let url = "https://nuvama.example/login?api_key=SECRET".to_owned();
        let reply = Reply {
            status: 200,
            body: json!({ "login_url": url }),
        };
        let waiting = LoginState::Waiting {
            id: 7,
            url: url.clone(),
        };
        let confirm = LoginState::Confirm {
            id: 7,
            url,
            account: "A1".into(),
            stored: None,
        };
        let said = format!("{reply:?} {waiting:?} {confirm:?}");
        assert!(!said.contains("SECRET"), "{said}");
    }
}
