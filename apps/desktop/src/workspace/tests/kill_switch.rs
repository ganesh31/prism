//! The kill switch: its button, its keys and the strip in every window.

use super::*;

const STRIP: &str = "Kill switch on: new orders and changes are blocked, cancels still work";
const KEYS: &str = if cfg!(target_os = "macos") {
    "cmd-shift-k"
} else {
    "ctrl-shift-k"
};

fn on() -> EngineState {
    EngineState {
        halted: true,
        halts: 1,
        ..calm()
    }
}

fn halt(on: bool) -> (&'static str, &'static str, Option<serde_json::Value>) {
    let body = match on {
        true => json!({ "halt": true }),
        // Of the time that was shown.
        false => json!({ "halt": false, "halts": 1 }),
    };
    ("POST", "/api/v1/killswitch", Some(body))
}

fn done() -> Answered {
    reply(200, json!({ "status": "success" }))
}

/// Presses the keys in this window, which is in front.
fn press_in(window: AnyWindowHandle, app: &TestApp, cx: &mut TestAppContext) {
    cx.update_window(window, |_, window, cx| {
        window.activate_window();
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(window, |_, window, cx| window.press(KEYS, cx))
        .unwrap();
    app.draw(cx);
}

fn sees_strip(window: AnyWindowHandle, cx: &mut TestAppContext) -> bool {
    cx.run_until_parked();
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.try_find_by_label(STRIP).is_some()
    })
    .unwrap()
}

#[gpui_kit::test]
async fn one_click_turns_it_on(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_app(dir.path(), cx).await;
    app.connect(calm(), cx);
    app.click("Kill switch", cx);
    app.answers(halt(true), done(), cx);
    assert_eq!(app.label("question", cx), None);
    assert!(app.sees("Kill switch", cx), "until the engine says so");
    app.engine
        .reports
        .send(Report::KillSwitch {
            halted: true,
            halts: 1,
        })
        .unwrap();
    assert!(app.sees("Kill switch on", cx));
    assert_eq!(app.notes(cx), [""; 0]);
}

#[gpui_kit::test]
async fn turning_it_off_asks_first(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_app(dir.path(), cx).await;
    app.connect(on(), cx);
    let question = "Turn the kill switch off? New orders and changes will go through again.";
    for key in ["enter", "escape"] {
        app.click("Kill switch on", cx);
        assert_eq!(app.label("question", cx).unwrap(), question);
        app.press(key, cx);
        app.asks_nothing(cx);
        cx.executor().advance_clock(Duration::from_millis(400));
        assert_eq!(app.label("question", cx), None);
    }
    app.click("Kill switch on", cx);
    app.click("Keep on", cx);
    app.asks_nothing(cx);
    cx.executor().advance_clock(Duration::from_millis(400));
    app.click("Kill switch on", cx);
    app.click("Turn off", cx);
    app.answers(halt(false), done(), cx);
    assert!(app.sees("Kill switch on", cx));
    app.say(calm(), cx);
    assert!(app.sees("Kill switch", cx));
}

#[gpui_kit::test]
async fn turning_it_off_is_about_the_time_you_saw(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_app(dir.path(), cx).await;
    app.connect(on(), cx);
    app.click("Kill switch on", cx);
    // Turned on again while the question is open.
    app.say(EngineState { halts: 2, ..on() }, cx);
    app.click("Turn off", cx);
    let again = json!({ "code": "halted_again", "message": "it was turned on again since" });
    app.answers(halt(false), reply(409, again), cx);
    let said = "The kill switch can't be turned off: it was turned on again since";
    assert_eq!(app.notes(cx), [said]);
}

#[gpui_kit::test]
async fn a_failure_is_said_though_its_window_is_closed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_app(dir.path(), cx).await;
    app.connect(calm(), cx);
    let chart = app.pop_out(Chart, cx);
    press_in(chart, &app, cx);
    close(chart, cx);
    app.answers(halt(true), Err(link::AskError::NoAnswer), cx);
    let said = "No answer from the engine: the kill switch may not be on";
    assert_eq!(app.notes(cx), [said]);
}

#[gpui_kit::test]
async fn the_keys_only_turn_it_on(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_app(dir.path(), cx).await;
    app.connect(calm(), cx);
    press_in(app.window, &app, cx);
    app.answers(halt(true), done(), cx);
    app.say(on(), cx);
    press_in(app.window, &app, cx);
    app.answers(halt(true), done(), cx);
    // Whatever else is going on.
    app.click("Kill switch on", cx);
    assert!(app.label("question", cx).is_some());
    press_in(app.window, &app, cx);
    app.answers(halt(true), done(), cx);
    let widget = app.widget(Chart, cx);
    app.act(cx, |w, _, cx| w.pop_out(&widget, cx));
    let chart = app.popped(Chart, cx).unwrap();
    press_in(chart, &app, cx);
    app.answers(halt(true), done(), cx);
}

#[gpui_kit::test]
async fn every_window_shows_the_strip(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_app(dir.path(), cx).await;
    let chart = app.pop_out(Chart, cx);
    let strips = |app: &TestApp, cx: &mut TestAppContext| {
        (sees_strip(app.window, cx), sees_strip(chart, cx))
    };
    app.connect(calm(), cx);
    assert_eq!(strips(&app, cx), (false, false));
    app.say(on(), cx);
    assert_eq!(strips(&app, cx), (true, true));
    app.engine.tell(Status::Reconnecting);
    assert_eq!(strips(&app, cx), (false, false), "not known now");
    app.connect(on(), cx);
    assert_eq!(strips(&app, cx), (true, true));
    app.say(calm(), cx);
    assert_eq!(strips(&app, cx), (false, false));
}

#[gpui_kit::test]
async fn it_says_when_it_did_not_work(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_app(dir.path(), cx).await;
    app.connect(calm(), cx);
    let refused = json!({ "code": "internal_error", "message": "it broke" });
    for (answer, said) in [
        (
            Err(link::AskError::NoAnswer),
            "No answer from the engine: the kill switch may not be on",
        ),
        (
            Err(link::AskError::NotConnected),
            "The kill switch can't be turned on: the engine is not connected",
        ),
        (
            reply(500, refused.clone()),
            "The kill switch can't be turned on: it broke",
        ),
    ] {
        app.click("Kill switch", cx);
        app.answers(halt(true), answer, cx);
        assert_eq!(app.notes(cx), [said]);
        assert!(app.sees("Kill switch", cx));
    }
    // It is said in the window you are in.
    let chart = app.pop_out(Chart, cx);
    press_in(chart, &app, cx);
    app.answers(halt(true), Err(link::AskError::NotConnected), cx);
    let said = "The kill switch can't be turned on: the engine is not connected";
    assert_eq!(notes(chart, cx), [said]);
    assert_eq!(app.notes(cx), [""; 0]);

    app.say(on(), cx);
    for (answer, said) in [
        (
            Err(link::AskError::NoAnswer),
            "No answer from the engine: the kill switch may still be on",
        ),
        (
            reply(500, refused),
            "The kill switch can't be turned off: it broke",
        ),
    ] {
        app.click("Kill switch on", cx);
        app.click("Turn off", cx);
        app.answers(halt(false), answer, cx);
        assert_eq!(app.notes(cx), [said]);
    }
}

#[gpui_kit::test]
async fn the_button_is_disabled_without_an_engine(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_app(dir.path(), cx).await;
    app.click("Kill switch", cx);
    app.asks_nothing(cx);
    app.connect(on(), cx);
    app.engine.tell(Status::Reconnecting);
    app.click("Kill switch", cx);
    app.asks_nothing(cx);
    assert_eq!(app.label("question", cx), None);
}

#[gpui_kit::test]
async fn a_lost_switch_is_reported(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_app(dir.path(), cx).await;
    app.connect(on(), cx);
    app.engine.tell(Status::Reconnecting);
    app.connect(calm(), cx);
    let said = "The kill switch is off now; it was on before the connection was lost";
    assert_eq!(app.notes(cx), [said]);
}

#[gpui_kit::test]
async fn it_works_on_the_start_screen(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_at_start(dir.path(), cx).await;
    app.connect(calm(), cx);
    app.click("Kill switch", cx);
    app.answers(halt(true), done(), cx);
    press_in(app.window, &app, cx);
    app.answers(halt(true), done(), cx);
    app.say(on(), cx);
    assert!(sees_strip(app.window, cx));
    assert!(app.sees("Where should orders go?", cx));
}
