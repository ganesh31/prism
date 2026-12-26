//! Whether there are live prices, and logging in to Nuvama for them.

use super::*;

const LOGIN: &str = "/api/v1/login/nuvama";
const PAGE: &str = "https://nuvama.test/login?api_key=k";

fn login_page() -> Answered {
    reply(200, json!({ "login_id": 7, "login_url": PAGE }))
}

pub(super) fn confirm(account: &str, stored: Option<&str>) -> Answered {
    let body = json!({ "login": "confirm", "account_id": account, "stored_account_id": stored });
    reply(200, body)
}

pub(super) fn login(is: &str) -> Answered {
    reply(200, json!({ "login": is }))
}

pub(super) fn refused(status: u16, code: &str, message: &str) -> Answered {
    reply(status, json!({ "code": code, "message": message }))
}

impl TestApp {
    /// Clicks Log in, up to the page in the browser.
    pub(super) fn logs_in(&mut self, cx: &mut TestAppContext) {
        self.click("Log in to Nuvama", cx);
        self.answers(("POST", LOGIN, None), login_page(), cx);
    }

    /// The app asks how the login is going; the engine answers this.
    pub(super) fn polls(&mut self, answer: Answered, cx: &mut TestAppContext) {
        self.asks_nothing(cx);
        cx.executor().advance_clock(Duration::from_secs(1));
        let path = format!("{LOGIN}?login_id=7");
        self.answers(("GET", &path, None), answer, cx);
    }

    /// The app's answer about an account, and what the engine says to it.
    pub(super) fn answered(
        &mut self,
        account: &str,
        accept: bool,
        answer: Answered,
        cx: &mut TestAppContext,
    ) {
        let body = json!({ "login_id": 7, "account_id": account, "accept": accept });
        let path = format!("{LOGIN}/confirm");
        self.answers(("POST", &path, Some(body)), answer, cx);
    }

    /// No login is under way any more.
    fn is_idle(&mut self, cx: &mut TestAppContext) {
        cx.executor().advance_clock(Duration::from_secs(3));
        self.asks_nothing(cx);
        assert_eq!(self.label("question", cx), None);
        assert!(!self.sees("Waiting for login", cx));
        assert!(self.sees("Log in to Nuvama", cx));
    }
}

/// A question takes a moment to go.
fn closes(cx: &mut TestAppContext) {
    cx.executor().advance_clock(Duration::from_millis(400));
}

/// An app whose Nuvama session has expired.
async fn expired(dir: &Path, cx: &mut TestAppContext) -> TestApp {
    let mut app = open_app(dir, cx).await;
    app.connect(with_session(calm(), "nuvama", Session::Expired), cx);
    app
}

#[gpui_kit::test]
async fn log_in_opens_the_page_and_waits(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = expired(dir.path(), cx).await;
    app.logs_in(cx);
    assert_eq!(cx.opened_url().as_deref(), Some(PAGE));
    assert!(app.sees("Waiting for login", cx));
    assert!(!app.sees("Log in to Nuvama", cx));
    cx.update(|cx| cx.open_url("https://elsewhere.test"));
    app.click("Open page again", cx);
    assert_eq!(cx.opened_url().as_deref(), Some(PAGE));
    app.polls(login("waiting"), cx);
    assert!(app.sees("Waiting for login", cx));
    app.polls(login("done"), cx);
    app.is_idle(cx);
    assert_eq!(app.notes(cx), [""; 0]);
}

#[gpui_kit::test]
async fn a_login_that_cannot_start_says_why(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = expired(dir.path(), cx).await;
    let odd = json!({ "login_id": 7, "login_url": "file:///etc/passwd" });
    for (answer, said) in [
        (
            refused(409, "broker_not_set_up", "Nuvama is not set up"),
            "Not logged in: Nuvama is not set up",
        ),
        (
            reply(200, odd),
            "Not logged in: the engine gave no login page",
        ),
        (
            Err(link::AskError::NoAnswer),
            "Not logged in: no answer from the engine",
        ),
    ] {
        app.click("Log in to Nuvama", cx);
        app.answers(("POST", LOGIN, None), answer, cx);
        assert_eq!(app.notes(cx), [said]);
        app.is_idle(cx);
    }
    assert_eq!(cx.opened_url(), None);
}

#[gpui_kit::test]
async fn a_login_that_ended_says_so(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = expired(dir.path(), cx).await;
    app.logs_in(cx);
    app.polls(refused(409, "login_ended", "the login has run out"), cx);
    assert_eq!(app.notes(cx), ["Not logged in: the login has run out"]);
    app.is_idle(cx);
}

#[gpui_kit::test]
async fn a_new_account_is_asked_about(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = expired(dir.path(), cx).await;
    app.logs_in(cx);
    app.polls(confirm("ACC2", Some("ACC1")), cx);
    let question = "Use Nuvama account ACC2? The last one was ACC1.";
    assert_eq!(app.label("question", cx).unwrap(), question);
    app.click("Use", cx);
    app.answered("ACC2", true, login("done"), cx);
    app.is_idle(cx);

    app.logs_in(cx);
    app.polls(confirm("ACC2", None), cx);
    let question = "Use Nuvama account ACC2? It is the first one.";
    assert_eq!(app.label("question", cx).unwrap(), question);
    app.click("Don't use", cx);
    app.answered("ACC2", false, login("declined"), cx);
    app.is_idle(cx);
    assert_eq!(app.notes(cx), [""; 0]);
}

#[gpui_kit::test]
async fn enter_and_escape_answer_nothing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = expired(dir.path(), cx).await;
    app.logs_in(cx);
    app.polls(confirm("ACC2", None), cx);
    for key in ["enter", "escape", "space"] {
        app.press(key, cx);
        // The question may close. It is not answered.
        app.polls(confirm("ACC2", None), cx);
        if app.label("question", cx).is_none() {
            app.click("Confirm account", cx);
        }
        assert!(app.label("question", cx).is_some(), "{key}");
    }
    app.click("Use", cx);
    app.answered("ACC2", true, login("done"), cx);
}

#[gpui_kit::test]
async fn an_account_that_changed_is_asked_again(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = expired(dir.path(), cx).await;
    app.logs_in(cx);
    app.polls(confirm("ACC2", Some("ACC1")), cx);
    // Another callback came while the question was open.
    app.polls(confirm("ACC3", Some("ACC1")), cx);
    closes(cx);
    let question = "Use Nuvama account ACC3? The last one was ACC1.";
    assert_eq!(app.label("question", cx).unwrap(), question);
    app.click("Use", cx);
    app.answered(
        "ACC3",
        true,
        refused(409, "login_changed", "another login"),
        cx,
    );
    closes(cx);
    assert_eq!(app.label("question", cx), None);
    app.polls(confirm("ACC4", Some("ACC1")), cx);
    let question = "Use Nuvama account ACC4? The last one was ACC1.";
    assert_eq!(app.label("question", cx).unwrap(), question);
    // It runs out while you think.
    app.polls(refused(409, "login_ended", "it has run out"), cx);
    assert_eq!(app.notes(cx), ["Not logged in: it has run out"]);
    app.is_idle(cx);
}

#[gpui_kit::test]
async fn an_answer_that_fails_can_be_given_again(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = expired(dir.path(), cx).await;
    app.logs_in(cx);
    app.polls(confirm("ACC2", None), cx);
    for (answer, said) in [
        (
            refused(500, "keychain", "the keychain is locked"),
            "Not logged in: the keychain is locked",
        ),
        (
            Err(link::AskError::NoAnswer),
            "Not logged in: no answer from the engine",
        ),
    ] {
        app.click("Use", cx);
        app.answered("ACC2", true, answer, cx);
        assert_eq!(app.notes(cx), [said]);
        app.polls(confirm("ACC2", None), cx);
        app.click("Confirm account", cx);
    }
    app.click("Use", cx);
    app.answered("ACC2", true, login("done"), cx);
    app.is_idle(cx);
}

#[gpui_kit::test]
async fn cancel_ends_the_login(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = expired(dir.path(), cx).await;
    app.logs_in(cx);
    app.click("Cancel", cx);
    app.answered("", false, Err(link::AskError::NoAnswer), cx);
    let said = "The login is not cancelled: no answer from the engine";
    assert_eq!(app.notes(cx), [said]);
    app.polls(login("waiting"), cx);
    app.click("Cancel", cx);
    app.answered("", false, login("declined"), cx);
    app.is_idle(cx);
    assert_eq!(app.notes(cx), [""; 0]);
}

#[gpui_kit::test]
async fn a_lost_connection_keeps_the_login(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = expired(dir.path(), cx).await;
    app.logs_in(cx);
    for lost in [link::AskError::NotConnected, link::AskError::NoAnswer] {
        app.polls(Err(lost), cx);
        assert!(app.sees("Waiting for login", cx));
    }
    app.polls(login("done"), cx);
    app.is_idle(cx);
}

#[gpui_kit::test]
async fn log_in_is_offered_only_where_it_helps(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_app(dir.path(), cx).await;
    let out = with_session(calm(), "dhan_sandbox", Session::Expired);
    app.connect(with_session(out, "nuvama", Session::NotSetUp), cx);
    assert!(!app.sees("Log in to Nuvama", cx));
    assert!(!app.sees("Log in to Dhan sandbox", cx));
    // Logged in: again, for another account.
    app.say(calm(), cx);
    assert!(!app.sees("Log in to Nuvama", cx));
    app.click("Live prices", cx);
    app.click("Log in to Nuvama again", cx);
    app.answers(("POST", LOGIN, None), login_page(), cx);
    assert!(app.sees("Waiting for login", cx));
}

#[gpui_kit::test]
async fn live_prices_follow_the_login(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_app(dir.path(), cx).await;
    let unknown = "Live prices unknown";
    assert_eq!(app.label("prices", cx).unwrap(), unknown);
    app.connect(calm(), cx);
    for (session, said, offered) in [
        (Session::LoggedIn, "Live prices", false),
        (Session::Expired, "No live prices", true),
        (Session::NotSetUp, "No live prices", false),
    ] {
        app.say(with_session(calm(), "nuvama", session), cx);
        assert_eq!(app.label("prices", cx).unwrap(), said);
        assert_eq!(app.label("log-in", cx).is_some(), offered, "{session:?}");
        // It is not a broker you use, and Dhan's login is not shown either.
        assert!(!app.sees(&format!("Nuvama: {}", session.said()), cx));
        assert!(!app.sees("Dhan sandbox: logged in", cx));
    }
    app.engine.tell(Status::Reconnecting);
    assert_eq!(app.label("prices", cx).unwrap(), unknown);
}
