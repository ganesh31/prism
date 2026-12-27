//! The start screen, and going back to it with Switch.

use super::prices::{confirm, login, refused};
use super::*;

const TITLE: &str = "Where should orders go?";
const PAPER: &str = "Paper trading";
const DHAN: &str = "Dhan sandbox";

fn to_dhan() -> (&'static str, &'static str, Option<serde_json::Value>) {
    settings(json!({ "active": "dhan_sandbox", "paper_mode": false }))
}

fn to_paper() -> (&'static str, &'static str, Option<serde_json::Value>) {
    settings(json!({ "paper_mode": true }))
}

fn ok() -> Answered {
    reply(200, json!({}))
}

/// Paper trading, chosen on the start screen some time.
fn at_paper() -> EngineState {
    EngineState {
        paper_mode: true,
        ..calm()
    }
}

/// Dhan was chosen, but can't take orders since the engine started.
fn fallen(session: Session) -> EngineState {
    EngineState {
        orders_to: "paper".into(),
        ..with_session(at_dhan(), "dhan_sandbox", session)
    }
}

impl TestApp {
    /// Whether the start screen is shown, and not the workspace.
    fn at_start(&self, cx: &mut TestAppContext) -> bool {
        let start = self.sees(TITLE, cx);
        assert_eq!(self.sees("Pop out Watchlist", cx), !start);
        assert_eq!(self.label("switch", cx).is_some(), !start);
        assert_eq!(self.label("add-widget", cx).is_some(), !start);
        start
    }
}

#[gpui_kit::test]
async fn the_app_opens_with_a_choice(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_at_start(dir.path(), cx).await;
    assert!(app.at_start(cx));
    assert!(!app.sees(PAPER, cx), "the engine has not named its brokers");
    app.connect(calm(), cx);
    assert!(app.at_start(cx));
    assert!(app.sees(PAPER, cx) && app.sees(DHAN, cx));
    assert!(app.sees("Simulated orders, no broker involved", cx));
    assert!(app.sees("The broker's test system, no real money", cx));
    // It takes no orders. And there is nothing to go back to yet.
    assert!(!app.sees("Nuvama", cx));
    assert!(!app.sees("Back", cx));
    // Known from before, but not to be chosen now.
    app.engine.tell(Status::Reconnecting);
    app.click(PAPER, cx);
    app.asks_nothing(cx);
    assert!(app.at_start(cx));
}

#[gpui_kit::test]
async fn the_last_choice_is_marked(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_at_start(dir.path(), cx).await;
    app.connect(calm(), cx);
    let marked = |app: &TestApp, cx: &mut TestAppContext| {
        ["mark-paper", "mark-dhan_sandbox"].map(|id| app.label(id, cx))
    };
    assert_eq!(marked(&app, cx), [None, None], "nothing was ever chosen");
    let last = || Some("Last time".to_owned());
    app.say(at_paper(), cx);
    assert_eq!(marked(&app, cx), [last(), None]);
    app.say(fallen(Session::Expired), cx);
    assert_eq!(marked(&app, cx), [None, last()]);
    app.say(at_dhan(), cx);
    // It is a mark, not a preselection.
    for key in ["enter", "space"] {
        app.press(key, cx);
        app.asks_nothing(cx);
        assert!(app.at_start(cx));
    }
}

#[gpui_kit::test]
async fn choosing_the_last_one_goes_straight_in(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    for (state, choice) in [(at_paper(), PAPER), (at_dhan(), DHAN)] {
        let mut app = open_at_start(dir.path(), cx).await;
        app.connect(state, cx);
        app.click(choice, cx);
        app.asks_nothing(cx);
        assert!(!app.at_start(cx));
        assert_eq!(app.label("mode", cx).unwrap(), choice);
        app.quit(cx);
    }
}

#[gpui_kit::test]
async fn another_choice_goes_in_when_the_engine_says_so(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    for (before, choice, request, after) in [
        (at_paper(), DHAN, to_dhan(), at_dhan()),
        (at_dhan(), PAPER, to_paper(), at_paper()),
        // The first choice of all is saved, though orders go to paper already.
        (calm(), PAPER, to_paper(), at_paper()),
    ] {
        let mut app = open_at_start(dir.path(), cx).await;
        app.connect(before.clone(), cx);
        app.click(choice, cx);
        // Not again, and not another, while the first request is open.
        app.click(PAPER, cx);
        app.click(DHAN, cx);
        app.answers(request, ok(), cx);
        app.asks_nothing(cx);
        app.say(before, cx);
        assert!(app.at_start(cx), "until the engine says so");
        app.say(after, cx);
        assert!(!app.at_start(cx));
        assert_eq!(app.notes(cx), [""; 0]);
        app.quit(cx);
    }
}

#[gpui_kit::test]
async fn a_broker_that_is_not_logged_in_cannot_be_chosen(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    for (session, title, fix) in [
        (
            Session::Expired,
            "Dhan sandbox: expired",
            "Run `prism-engine secrets set dhan_sandbox.access_token`, then start the engine again",
        ),
        (
            Session::NotSetUp,
            "Dhan sandbox: not set up",
            "Run `prism-engine secrets set dhan_sandbox.client_id` and `prism-engine secrets set dhan_sandbox.access_token`, then start the engine again",
        ),
    ] {
        let mut app = open_at_start(dir.path(), cx).await;
        app.connect(fallen(session), cx);
        assert!(app.at_start(cx), "paper is not what you chose");
        assert!(app.sees(fix, cx));
        app.click(title, cx);
        app.asks_nothing(cx);
        app.click(PAPER, cx);
        app.answers(to_paper(), ok(), cx);
        app.say(with_session(at_paper(), "dhan_sandbox", session), cx);
        assert!(!app.at_start(cx));
        app.quit(cx);
    }
}

#[gpui_kit::test]
async fn open_orders_are_asked_about(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_at_start(dir.path(), cx).await;
    app.connect(at_paper(), cx);
    let refused = |open| {
        let body = json!({ "code": "open_orders", "message": "no", "open_orders": open });
        reply(409, body)
    };
    for (open, question) in [
        (
            json!(3),
            "3 orders are open at Paper. They keep running there, but you won't see them here. Switch anyway?",
        ),
        (
            json!(1),
            "1 order is open at Paper. It keeps running there, but you won't see it here. Switch anyway?",
        ),
        (
            json!(null),
            "Prism can't tell whether orders are open at Paper. Any that are keep running there, but you won't see them here. Switch anyway?",
        ),
    ] {
        app.click(DHAN, cx);
        app.answers(to_dhan(), refused(open.clone()), cx);
        assert_eq!(app.label("question", cx).unwrap(), question);
        // A key meant for something else is no yes.
        match open.is_null() {
            true => app.press("enter", cx),
            false => app.click("Don't switch", cx),
        }
        app.asks_nothing(cx);
        cx.executor().advance_clock(Duration::from_millis(400));
        assert_eq!(app.label("question", cx), None);
        assert!(app.at_start(cx));
    }
    app.click(DHAN, cx);
    app.answers(to_dhan(), refused(json!(3)), cx);
    app.click("Switch", cx);
    let mut sure = to_dhan();
    sure.2.as_mut().unwrap()["confirm"] = json!(true);
    app.answers(sure, ok(), cx);
    app.say(at_dhan(), cx);
    assert!(!app.at_start(cx));
    assert_eq!(app.notes(cx), [""; 0]);
}

#[gpui_kit::test]
async fn a_choice_that_failed_says_why(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_at_start(dir.path(), cx).await;
    app.connect(at_paper(), cx);
    let refused = json!({ "code": "not_logged_in", "message": "log in first" });
    let silent = "No answer from the engine: choose again";
    for (answer, said) in [
        (reply(409, refused), "Not changed: log in first"),
        (Err(link::AskError::NoAnswer), silent),
        (
            Err(link::AskError::NotConnected),
            "Not changed: the engine is not connected",
        ),
    ] {
        app.click(DHAN, cx);
        app.answers(to_dhan(), answer, cx);
        assert_eq!(app.notes(cx), [said]);
        assert!(app.at_start(cx));
    }
    // It said yes, and then nothing.
    app.click(DHAN, cx);
    app.answers(to_dhan(), ok(), cx);
    cx.executor().advance_clock(Duration::from_secs(6));
    assert_eq!(app.notes(cx), [silent]);
    // It said yes, but Dhan's session ended meanwhile.
    app.click(DHAN, cx);
    app.answers(to_dhan(), ok(), cx);
    app.say(fallen(Session::Expired), cx);
    assert!(app.at_start(cx));
    app.click(PAPER, cx);
    app.answers(to_paper(), ok(), cx);
}

#[gpui_kit::test]
async fn a_lost_connection_ends_the_choice(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_at_start(dir.path(), cx).await;
    app.connect(at_paper(), cx);
    app.click(DHAN, cx);
    // Whether it was heard is not known. The next status tells.
    let _unanswered = app.engine.asked().expect("a request");
    app.engine.tell(Status::Reconnecting);
    app.draw(cx);
    app.connect(at_paper(), cx);
    app.asks_nothing(cx);
    assert!(app.at_start(cx));
    app.say(at_dhan(), cx);
    assert!(app.at_start(cx), "you were not asked again");
    app.click(DHAN, cx);
    app.asks_nothing(cx);
    assert!(!app.at_start(cx));
    assert_eq!(app.notes(cx), [""; 0]);
}

#[gpui_kit::test]
async fn popped_out_windows_wait_for_the_choice(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    app.pop_out(Chart, cx);
    app.quit(cx);
    // Closed again without a choice.
    let app = open_at_start(dir.path(), cx).await;
    assert_eq!(app.popped(Chart, cx), None);
    app.quit(cx);
    let mut app = open_at_start(dir.path(), cx).await;
    assert_eq!(app.shape(cx), DEFAULT);
    app.connect(at_paper(), cx);
    assert_eq!(app.popped(Chart, cx), None);
    app.click(PAPER, cx);
    assert!(app.popped(Chart, cx).is_some());
}

#[gpui_kit::test]
async fn switch_goes_back_to_the_choice(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_app(dir.path(), cx).await;
    app.connect(at_paper(), cx);
    let chart = app.pop_out(Chart, cx);
    for back in ["Back", PAPER] {
        app.click("Switch", cx);
        assert!(app.at_start(cx));
        assert_eq!(app.label("mark-paper", cx).unwrap(), "Now");
        assert_eq!(app.popped(Chart, cx), Some(chart));
        app.click(back, cx);
        app.asks_nothing(cx);
        assert!(!app.at_start(cx));
    }
    app.click("Switch", cx);
    app.click(DHAN, cx);
    app.answers(to_dhan(), ok(), cx);
    app.say(at_dhan(), cx);
    assert!(!app.at_start(cx));
    assert_eq!(app.label("mode", cx).unwrap(), DHAN);
    assert_eq!(app.popped(Chart, cx), Some(chart));
}

#[gpui_kit::test]
async fn a_replay_locks_switch(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_at_start(dir.path(), cx).await;
    let replay = |state: EngineState| EngineState {
        orders_to: "replay".into(),
        replaying: true,
        ..state
    };
    // The choice counts once the replay ends.
    app.connect(replay(at_paper()), cx);
    app.click(DHAN, cx);
    app.answers(to_dhan(), ok(), cx);
    app.say(replay(at_dhan()), cx);
    assert!(!app.at_start(cx));
    assert_eq!(app.label("mode", cx).unwrap(), "Replay");
    app.click("Switch", cx);
    assert!(!app.at_start(cx));
}

#[gpui_kit::test]
async fn the_bar_says_where_orders_go(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_app(dir.path(), cx).await;
    assert_eq!(app.label("mode", cx).unwrap(), "Orders unknown");
    app.click("Switch", cx);
    assert!(!app.at_start(cx), "not while nothing can be chosen");
    app.connect(at_paper(), cx);
    assert_eq!(app.label("mode", cx).unwrap(), PAPER);
    app.say(fallen(Session::NotSetUp), cx);
    let said = "Paper trading: Dhan sandbox not set up";
    assert_eq!(app.label("mode", cx).unwrap(), said);
}

#[gpui_kit::test]
async fn the_start_screen_reports_no_session(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_at_start(dir.path(), cx).await;
    app.connect(at_dhan(), cx);
    app.say(with_session(at_dhan(), "nuvama", Session::Expired), cx);
    app.say(
        with_session(at_dhan(), "dhan_sandbox", Session::Expired),
        cx,
    );
    assert_eq!(app.notes(cx), [""; 0], "the choices say it");
}

#[gpui_kit::test]
async fn the_start_screen_fits_a_small_window(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_app(dir.path(), cx).await;
    app.connect(at_paper(), cx);
    app.click("Switch", cx);
    for width in [480., 1200.] {
        app.resize(width, cx);
        let ids = [
            "engine-status",
            "kill-switch",
            "choose-paper",
            "choose-dhan_sandbox",
            "back",
        ];
        app.all_fit(&ids, cx);
        cx.update_window(app.window, |_, window, _| {
            let bottom = window.viewport_size().height;
            assert!(window.find("back").bounds().bottom() <= bottom);
        })
        .unwrap();
    }
}

const STEP: &str = "Live prices come from Nuvama";
const CONTINUE: &str = "Continue without live prices";

/// The app at the step for live prices, with paper chosen.
async fn at_step(dir: &Path, nuvama: Session, cx: &mut TestAppContext) -> TestApp {
    let mut app = open_at_start(dir, cx).await;
    app.connect(with_session(at_paper(), "nuvama", nuvama), cx);
    assert!(!app.sees(STEP, cx));
    app.click(PAPER, cx);
    assert!(app.sees(STEP, cx));
    assert!(!app.sees(TITLE, cx) && !app.sees("Pop out Watchlist", cx));
    app
}

#[gpui_kit::test]
async fn the_step_offers_the_login(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = at_step(dir.path(), Session::Expired, cx).await;
    assert!(app.sees("Log in to Nuvama", cx));
    // You may go on whatever the engine does.
    app.engine.tell(Status::Reconnecting);
    app.click(CONTINUE, cx);
    app.asks_nothing(cx);
    assert!(!app.at_start(cx));
}

#[gpui_kit::test]
async fn the_step_follows_a_new_choice_too(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_at_start(dir.path(), cx).await;
    app.connect(with_session(at_paper(), "nuvama", Session::Expired), cx);
    app.click(DHAN, cx);
    app.answers(to_dhan(), ok(), cx);
    app.say(with_session(at_dhan(), "nuvama", Session::Expired), cx);
    assert!(app.sees(STEP, cx));
}

#[gpui_kit::test]
async fn a_finished_login_goes_in(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = at_step(dir.path(), Session::Expired, cx).await;
    app.logs_in(cx);
    app.polls(login("waiting"), cx);
    app.polls(login("done"), cx);
    assert!(app.sees(STEP, cx), "until the engine says so");
    app.say(at_paper(), cx);
    assert!(!app.at_start(cx));
    assert_eq!(app.label("prices", cx).unwrap(), "Live prices");
    assert_eq!(app.notes(cx), [""; 0]);
}

#[gpui_kit::test]
async fn a_login_that_fails_leaves_the_step(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = at_step(dir.path(), Session::Expired, cx).await;
    let offers_both = |app: &TestApp, cx: &mut TestAppContext| {
        assert!(app.sees(STEP, cx) && app.sees(CONTINUE, cx));
        assert!(app.sees("Log in to Nuvama", cx));
    };
    app.logs_in(cx);
    app.polls(refused(409, "login_ended", "it has run out"), cx);
    assert_eq!(app.notes(cx), ["Not logged in: it has run out"]);
    offers_both(&app, cx);
    app.logs_in(cx);
    app.click("Cancel", cx);
    app.answered("", false, login("declined"), cx);
    offers_both(&app, cx);
    app.logs_in(cx);
    app.polls(confirm("ACC2", None), cx);
    app.click("Don't use", cx);
    app.answered("ACC2", false, login("declined"), cx);
    offers_both(&app, cx);
}

#[gpui_kit::test]
async fn continuing_during_a_login_keeps_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = at_step(dir.path(), Session::Expired, cx).await;
    app.logs_in(cx);
    for width in [480., 900., 1200.] {
        app.resize(width, cx);
        app.all_fit(&["login-waiting", "open-login", "cancel-login"], cx);
    }
    app.click(CONTINUE, cx);
    assert!(!app.at_start(cx));
    assert!(app.sees("Waiting for login", cx));
    app.polls(login("done"), cx);
    assert!(!app.sees("Waiting for login", cx));
}

#[gpui_kit::test]
async fn not_set_up_shows_the_commands(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = at_step(dir.path(), Session::NotSetUp, cx).await;
    let how = "Run `prism-engine secrets set nuvama.api_key` and `prism-engine secrets set nuvama.api_secret`, then start the engine again";
    assert!(app.sees(how, cx));
    assert!(!app.sees("Log in to Nuvama", cx));
    app.click(CONTINUE, cx);
    assert!(!app.at_start(cx));
}

#[gpui_kit::test]
async fn switch_skips_the_step(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = at_step(dir.path(), Session::Expired, cx).await;
    app.click(CONTINUE, cx);
    app.click("Switch", cx);
    assert!(app.at_start(cx));
    app.click(DHAN, cx);
    app.answers(to_dhan(), ok(), cx);
    app.say(with_session(at_dhan(), "nuvama", Session::Expired), cx);
    assert!(!app.sees(STEP, cx));
    assert!(!app.at_start(cx));
}

#[gpui_kit::test]
async fn a_layout_that_was_never_shown_is_not_saved(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let sizes = |app: &TestApp, cx: &mut TestAppContext| {
        app.draw(cx);
        cx.update_window(app.window, |_, window, _| {
            ["Pop out Chart", "Pop out Orders"].map(|label| window.find_by_label(label).bounds())
        })
        .unwrap()
    };
    let fresh = tempfile::tempdir().unwrap();
    let app = open_app(fresh.path(), cx).await;
    let expected = sizes(&app, cx);
    app.quit(cx);
    // Its first start, closed without a choice. Also after a while.
    let app = open_at_start(dir.path(), cx).await;
    cx.executor().advance_clock(Duration::from_secs(1));
    app.quit(cx);
    let app = open_app(dir.path(), cx).await;
    assert_eq!(sizes(&app, cx), expected);
}

#[gpui_kit::test]
async fn there_is_no_way_back_while_a_choice_is_made(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_app(dir.path(), cx).await;
    app.connect(at_paper(), cx);
    app.click("Switch", cx);
    app.click(DHAN, cx);
    app.click("Back", cx);
    assert!(app.at_start(cx), "the engine may still make the change");
    let refused = json!({ "code": "not_logged_in", "message": "log in first" });
    app.answers(to_dhan(), reply(409, refused), cx);
    assert_eq!(app.notes(cx), ["Not changed: log in first"]);
    app.click("Back", cx);
    assert!(!app.at_start(cx));
}

#[gpui_kit::test]
async fn a_lost_connection_does_not_open_the_way_back(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_app(dir.path(), cx).await;
    app.connect(at_paper(), cx);
    app.click("Switch", cx);
    app.click(DHAN, cx);
    let open = app.engine.asked().expect("a request");
    app.engine.tell(Status::Reconnecting);
    app.draw(cx);
    app.click("Back", cx);
    assert!(app.at_start(cx), "the engine may still make the change");
    // Paper is what counts now, and would lead in as Back does.
    app.connect(at_paper(), cx);
    app.click(PAPER, cx);
    assert!(app.at_start(cx));
    open.answer.send(Err(link::AskError::NoAnswer)).unwrap();
    app.draw(cx);
    app.click("Back", cx);
    assert!(!app.at_start(cx));
}

#[gpui_kit::test]
async fn an_engine_of_another_version_is_named(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_at_start(dir.path(), cx).await;
    let said =
        "This engine and the app are of different versions: stop the engine, then start it again";
    app.connect(at_paper(), cx);
    assert!(!app.sees(said, cx));
    app.engine.reports.send(Report::Unreadable).unwrap();
    assert!(app.sees(said, cx));
    app.click(PAPER, cx);
    app.asks_nothing(cx);
    assert!(app.at_start(cx));
    app.engine.tell(Status::Reconnecting);
    assert!(!app.sees(said, cx));
    app.connect(at_paper(), cx);
    app.click(PAPER, cx);
    assert!(!app.at_start(cx));
    // What it said before may be wrong by now.
    app.engine.reports.send(Report::Unreadable).unwrap();
    assert_eq!(app.label("mode", cx).unwrap(), "Orders unknown");
}

#[gpui_kit::test]
async fn a_choice_that_is_not_saved_is_made_and_says_so(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let said = "Your choice could not be saved: it counts until the engine stops";
    for status_first in [false, true] {
        let mut app = open_at_start(dir.path(), cx).await;
        app.connect(at_paper(), cx);
        app.click(DHAN, cx);
        if status_first {
            app.say(at_dhan(), cx);
        }
        let full = json!({ "code": "not_saved", "message": "the disk is full" });
        app.answers(to_dhan(), reply(500, full), cx);
        app.say(at_dhan(), cx);
        assert!(!app.at_start(cx));
        assert_eq!(app.notes(cx), [said]);
        app.quit(cx);
    }
}

#[gpui_kit::test]
async fn a_token_found_expired_on_the_way_keeps_you_out(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_at_start(dir.path(), cx).await;
    app.connect(at_paper(), cx);
    app.click(DHAN, cx);
    app.answers(to_dhan(), ok(), cx);
    // Orders go there already, and it refuses them.
    app.say(
        with_session(at_dhan(), "dhan_sandbox", Session::Expired),
        cx,
    );
    assert!(app.at_start(cx));
    assert!(app.sees("Dhan sandbox: expired", cx));
    app.click(PAPER, cx);
    app.answers(to_paper(), ok(), cx);
}
