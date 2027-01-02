//! The chart widget, against a stand-in engine.

use std::cell::RefCell;
use std::rc::Rc;

use super::*;
use crate::chart::clock::TestClock;
use crate::chart::view::{End, Stretch};
use crate::charts::Sync;
use crate::quotes::{self, Ticked};

const INFY: &str = "/api/v1/history?symbol=INFY&exchange=NSE&interval=5m";

/// A price of INFY on Monday 28 December 2026, at an IST time.
fn tick(time: &str, ltp: &str, volume: u64) -> Report {
    let tick = json!({
        "instrument": key("INFY"),
        "ltp": ltp,
        "volume": volume,
        "time": format!("2026-12-28T{time}+05:30"),
        "previous_close": null,
    });
    Report::Tick(serde_json::from_value(tick).unwrap())
}

#[gpui_kit::test]
async fn every_tick_is_heard_in_order(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    let heard = Rc::new(RefCell::new(Vec::new()));
    let _listening = cx.update(|cx| {
        let heard = heard.clone();
        cx.subscribe(&quotes::the(cx), move |_, Ticked(tick), _| {
            heard.borrow_mut().push(tick.ltp.to_string());
        })
    });
    // They wait together, and are read at once.
    for ltp in ["100", "105", "99"] {
        app.engine.reports.send(tick("10:00:00", ltp, 1)).unwrap();
    }
    cx.run_until_parked();
    assert_eq!(*heard.borrow(), ["100", "105", "99"]);
}

/// Sets the clock to an IST time on that Monday. It runs on by itself.
fn clock(time: &str, cx: &mut TestAppContext) {
    let at = format!("2026-12-28T{time}+05:30").parse().unwrap();
    let since = cx.executor().now();
    cx.update(|cx| cx.set_global(TestClock { at, since }));
}

/// A page of candles at IST times on that Monday, each from its price to 1
/// more and back, with 10 traded.
fn page(candles: &[(&str, u32)], older: Option<&str>) -> Answered {
    let row = |(time, price): &(&str, u32)| {
        let time: chrono::DateTime<chrono::Utc> = match time.len() {
            5 => format!("2026-12-28T{time}:00+05:30"),
            _ => format!("{time}T00:00:00Z"),
        }
        .parse()
        .unwrap();
        json!({
            "timestamp": time.timestamp(),
            "open": price.to_string(),
            "high": (price + 1).to_string(),
            "low": price.to_string(),
            "close": price.to_string(),
            "volume": 10,
        })
    };
    let rows: Vec<_> = candles.iter().map(row).collect();
    reply(
        200,
        json!({ "status": "success", "data": rows, "older": older }),
    )
}

fn refusal(status: u16, code: &str, message: &str) -> Answered {
    reply(
        status,
        json!({ "status": "error", "code": code, "message": message }),
    )
}

/// Connected at 10:00:30, with INFY in the chart.
async fn with_infy(dir: &Path, cx: &mut TestAppContext) -> TestApp {
    let mut app = open_app(dir, cx).await;
    clock("10:00:30", cx);
    app.connect(calm(), cx);
    app.choose("INFY", cx);
    app
}

impl TestApp {
    /// The next request of a chart.
    fn chart_asks(&mut self, path: &str, cx: &mut TestAppContext) -> Ask {
        self.asks_nothing(cx);
        let ask = self.engine.history.pop_front().expect("a chart's request");
        assert_eq!((ask.method.as_str(), &*ask.path), ("GET", path));
        ask
    }

    fn charts_ask_nothing(&mut self, cx: &mut TestAppContext) {
        self.asks_nothing(cx);
        let asked: Vec<_> = self.engine.history.iter().map(|ask| &ask.path).collect();
        assert!(asked.is_empty(), "{asked:?}");
    }

    fn chart_gets(&mut self, path: &str, answer: Answered, cx: &mut TestAppContext) {
        let ask = self.chart_asks(path, cx);
        assert!(ask.answer.send(answer).is_ok(), "nobody waits for it");
        self.draw(cx);
    }

    fn chart_hears(&self, report: Report, cx: &mut TestAppContext) {
        self.engine.reports.send(report).unwrap();
        self.draw(cx);
    }

    fn readout(&self, cx: &mut TestAppContext) -> String {
        self.label("readout", cx).expect("a readout")
    }

    fn chart_note(&self, cx: &mut TestAppContext) -> Option<String> {
        self.label("chart-note", cx)
    }

    fn waits(&self, seconds: u64, cx: &mut TestAppContext) {
        cx.executor().advance_clock(Duration::from_secs(seconds));
        self.draw(cx);
    }
}

#[gpui_kit::test]
async fn a_chosen_symbol_is_loaded_and_followed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_infy(dir.path(), cx).await;
    assert_eq!(app.chart_note(cx).unwrap(), "Loading…");
    app.chart_gets(INFY, page(&[("09:55", 99), ("10:00", 100)], None), cx);
    assert_eq!(app.chart_note(cx), None);
    assert_eq!(app.readout(cx), "O 100.00 H 101.00 L 100.00 C 100.00 V 10");
    app.chart_hears(tick("10:00:31", "98.5", 5000), cx);
    app.chart_hears(tick("10:00:32", "103", 6224), cx);
    assert_eq!(
        app.readout(cx),
        "O 100.00 H 103.00 L 98.50 C 103.00 V 1,234"
    );
    app.charts_ask_nothing(cx);
}

#[gpui_kit::test]
async fn a_late_answer_is_dropped(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_infy(dir.path(), cx).await;
    let infy = app.chart_asks(INFY, cx);
    app.choose("TCS", cx);
    let tcs = app.chart_asks(&INFY.replace("INFY", "TCS"), cx);
    infy.answer.send(page(&[("10:00", 100)], None)).ok();
    assert_eq!(app.chart_note(cx).unwrap(), "Loading…");
    app.click("1D", cx);
    let day = app.chart_asks("/api/v1/history?symbol=TCS&exchange=NSE&interval=D", cx);
    tcs.answer.send(page(&[("10:00", 100)], None)).ok();
    assert_eq!(app.chart_note(cx).unwrap(), "Loading…");
    day.answer.send(page(&[("2026-12-28", 7)], None)).unwrap();
    assert_eq!(app.readout(cx), "O 7.00 H 8.00 L 7.00 C 7.00 V 10");
}

#[gpui_kit::test]
async fn a_tick_during_loading_is_kept(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_infy(dir.path(), cx).await;
    let ask = app.chart_asks(INFY, cx);
    app.chart_hears(tick("10:00:31", "105", 50), cx);
    ask.answer.send(page(&[("10:00", 100)], None)).unwrap();
    assert_eq!(app.readout(cx), "O 100.00 H 105.00 L 100.00 C 105.00 V 10");
}

#[gpui_kit::test]
async fn a_symbol_with_a_sign_is_asked_for_whole(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_infy(dir.path(), cx).await;
    app.chart_asks(INFY, cx);
    let chart = app.charts(cx).remove(0);
    chart.update(cx, |chart, cx| chart.set_symbol(key("M&M"), cx));
    app.chart_asks(&INFY.replace("INFY", "M%26M"), cx);
}

#[gpui_kit::test]
async fn a_finished_candle_is_asked_for_once(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_infy(dir.path(), cx).await;
    app.chart_gets(INFY, page(&[("10:00", 100)], None), cx);
    // To 10:05:00, without a tick.
    app.waits(270, cx);
    app.charts_ask_nothing(cx);
    app.waits(1, cx);
    app.chart_gets(INFY, page(&[("10:00", 101)], None), cx);
    assert!(app.readout(cx).starts_with("O 101.00"));
    app.waits(298, cx);
    app.charts_ask_nothing(cx);
    app.waits(2, cx);
    app.chart_asks(INFY, cx);
}

#[gpui_kit::test]
async fn after_the_close_nothing_is_asked(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_infy(dir.path(), cx).await;
    clock("15:29:00", cx);
    // Asked for at 10:00, it is asked for again at once.
    app.chart_gets(INFY, page(&[("10:00", 100)], None), cx);
    app.chart_gets(INFY, page(&[("15:25", 100)], None), cx);
    app.waits(60, cx);
    app.charts_ask_nothing(cx);
    app.waits(1, cx);
    app.chart_gets(INFY, page(&[("15:25", 101)], None), cx);
    app.waits(3600, cx);
    app.charts_ask_nothing(cx);
}

#[gpui_kit::test]
async fn logging_in_loads_the_chart(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_app(dir.path(), cx).await;
    clock("10:00:30", cx);
    let out = with_session(calm(), "nuvama", Session::Expired);
    app.connect(out.clone(), cx);
    app.choose("INFY", cx);
    let no = refusal(409, "not_logged_in", "nuvama: log in first");
    app.chart_gets(INFY, no, cx);
    let note = app.chart_note(cx).unwrap();
    assert_eq!(note, "Log in to Nuvama to see candles");
    app.say(EngineState { halts: 1, ..out }, cx);
    app.waits(600, cx);
    app.charts_ask_nothing(cx);
    app.say(calm(), cx);
    app.chart_gets(INFY, page(&[("10:00", 100)], None), cx);
    assert_eq!(app.chart_note(cx), None);
}

#[gpui_kit::test]
async fn history_that_fails_is_asked_for_again(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_infy(dir.path(), cx).await;
    let fails = || refusal(502, "broker_unavailable", "no answer");
    for wait in [5, 10, 20, 40, 60, 60] {
        app.chart_gets(INFY, fails(), cx);
        assert_eq!(app.chart_note(cx).unwrap(), "History unavailable");
        app.waits(wait - 1, cx);
        app.charts_ask_nothing(cx);
        app.waits(1, cx);
        assert_eq!(app.chart_note(cx).unwrap(), "History unavailable");
    }
    app.chart_gets(INFY, Err(link::AskError::NoAnswer), cx);
    // Live prices go on meanwhile.
    app.chart_hears(tick("10:04:00", "105", 50), cx);
    assert!(app.readout(cx).contains("C 105.00"));
    app.waits(60, cx);
    app.chart_gets(INFY, page(&[("10:00", 100)], None), cx);
    assert_eq!(app.chart_note(cx), None);
}

#[gpui_kit::test]
async fn a_request_that_finds_no_engine_is_sent_again(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_infy(dir.path(), cx).await;
    // The connection that prices come through goes on.
    app.chart_gets(INFY, Err(link::AskError::NotConnected), cx);
    assert_eq!(app.chart_note(cx).unwrap(), "History unavailable");
    app.waits(5, cx);
    app.chart_gets(INFY, page(&[("10:00", 100)], None), cx);
    assert_eq!(app.chart_note(cx), None);
}

#[gpui_kit::test]
async fn an_unknown_symbol_says_so(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_infy(dir.path(), cx).await;
    let no = refusal(
        400,
        "unknown_symbol",
        "NSE:INFY is not in the symbol master",
    );
    app.chart_gets(INFY, no, cx);
    let note = app.chart_note(cx).unwrap();
    assert_eq!(note, "NSE:INFY is not in the symbol master");
    app.say(calm(), cx);
    app.waits(600, cx);
    app.charts_ask_nothing(cx);
    let new = EngineState {
        symbols_at: Some("2026-12-28T05:00:00Z".into()),
        ..calm()
    };
    app.say(new, cx);
    app.chart_gets(INFY, page(&[("10:00", 100)], None), cx);
}

#[gpui_kit::test]
async fn a_chart_says_why_it_is_empty(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_app(dir.path(), cx).await;
    clock("10:00:30", cx);
    let note = app.chart_note(cx).unwrap();
    assert_eq!(note, "Choose a symbol in a watchlist");
    app.choose("INFY", cx);
    assert_eq!(app.chart_note(cx).unwrap(), "Waiting for the engine");
    app.connect(calm(), cx);
    app.chart_gets(INFY, page(&[], None), cx);
    let note = app.chart_note(cx).unwrap();
    assert_eq!(note, "No candles for this symbol");
}

#[gpui_kit::test]
async fn a_new_connection_loads_again(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_infy(dir.path(), cx).await;
    app.chart_gets(INFY, page(&[("10:00", 100)], None), cx);
    app.chart_hears(tick("10:00:31", "100", 50), cx);
    app.chart_hears(Report::Status(Status::Reconnecting), cx);
    assert!(app.readout(cx).starts_with("O 100.00"), "they stay");
    assert_eq!(app.chart_note(cx), None);
    app.connect(calm(), cx);
    app.chart_gets(INFY, page(&[("10:00", 100)], None), cx);
    // What was traded while it was away is not this candle's.
    app.chart_hears(tick("10:00:40", "100", 9050), cx);
    app.chart_hears(tick("10:00:41", "100", 9052), cx);
    assert!(app.readout(cx).ends_with("V 12"), "{}", app.readout(cx));

    // Lost and back before the chart has looked.
    for status in [Status::Reconnecting, Status::Connected] {
        app.engine.tell(status);
    }
    app.say(calm(), cx);
    let ask = app.engine.asked().expect("the brokers");
    assert_eq!(ask.path, "/api/v1/brokers");
    app.chart_asks(INFY, cx);
}

#[gpui_kit::test]
async fn the_interval_comes_back_after_a_restart(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_infy(dir.path(), cx).await;
    app.chart_gets(INFY, page(&[("10:00", 100)], None), cx);
    app.click("1h", cx);
    app.chart_asks(&INFY.replace("5m", "1h"), cx);
    app.waits(5, cx);
    app.quit(cx);

    let mut app = open_app(dir.path(), cx).await;
    app.connect(calm(), cx);
    app.chart_asks(&INFY.replace("5m", "1h"), cx);
    app.quit(cx);

    // One this version can't read is the default one.
    let path = dir.path().join("layout.json");
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(saved.contains("1h"));
    std::fs::write(&path, saved.replace("1h", "soon")).unwrap();
    let mut app = open_app(dir.path(), cx).await;
    app.connect(calm(), cx);
    app.chart_asks(INFY, cx);
}

const DAY: &str = "/api/v1/history?symbol=INFY&exchange=NSE&interval=D";

/// This many daily candles up to a date, each a point higher than the one
/// before it. The last one is at 1000.
fn days(count: usize, last: &str, older: Option<&str>) -> Answered {
    let last: chrono::NaiveDate = last.parse().unwrap();
    let days: Vec<_> = (0..count)
        .rev()
        .map(|back| {
            let day = last - chrono::Days::new(back as u64);
            (day.to_string(), 1000 - back as u32)
        })
        .collect();
    let days: Vec<_> = days.iter().map(|(day, price)| (&**day, *price)).collect();
    page(&days, older)
}

impl TestApp {
    fn plot(&self, cx: &mut TestAppContext) -> gpui_kit::Bounds<gpui_kit::Pixels> {
        self.draw(cx);
        cx.update_window(self.window, |_, window, _| window.find("plot").bounds())
            .unwrap()
    }

    /// Where the candle this many before the last one is, at the normal zoom
    /// and place.
    fn candle(&self, back: usize, cx: &mut TestAppContext) -> gpui_kit::Point<gpui_kit::Pixels> {
        let plot = self.plot(cx);
        let axis = crate::chart::draw::PRICE_AXIS;
        let right = plot.origin.x + plot.size.width - px(axis);
        gpui_kit::point(right - px((back as f32 + 4.5) * 8.), plot.center().y)
    }

    fn points_at(&self, at: gpui_kit::Point<gpui_kit::Pixels>, cx: &mut TestAppContext) {
        cx.update_window(self.window, |_, window, cx| {
            let event = gpui_kit::MouseMoveEvent {
                position: at,
                pressed_button: None,
                modifiers: Default::default(),
            };
            window.dispatch_event(gpui_kit::InputEvent::to_platform_input(event), cx);
        })
        .unwrap();
        self.draw(cx);
    }

    /// Drags the candles this far to the right.
    fn drags(&self, by: f32, cx: &mut TestAppContext) {
        let from = self.plot(cx).center();
        cx.update_window(self.window, |_, window, cx| {
            window.drag(from, gpui_kit::point(from.x + px(by), from.y), cx);
        })
        .unwrap();
        self.draw(cx);
    }

    fn scrolls(&self, x: f32, y: f32, cx: &mut TestAppContext) {
        let delta = gpui_kit::ScrollDelta::Pixels(gpui_kit::point(px(x), px(y)));
        cx.update_window(self.window, |_, window, cx| {
            window.scroll("plot", delta, cx)
        })
        .unwrap();
        self.draw(cx);
    }

    /// The open of the candle at this point.
    fn open_at(&self, at: gpui_kit::Point<gpui_kit::Pixels>, cx: &mut TestAppContext) -> String {
        self.points_at(at, cx);
        let readout = self.readout(cx);
        readout.split(' ').nth(1).unwrap().to_owned()
    }
}

/// With INFY's daily candles, more than fit.
async fn with_days(dir: &Path, older: Option<&str>, cx: &mut TestAppContext) -> TestApp {
    let mut app = with_infy(dir, cx).await;
    app.click("1D", cx);
    app.chart_asks(INFY, cx);
    app.chart_gets(DAY, days(900, "2026-12-28", older), cx);
    app
}

#[gpui_kit::test]
async fn the_readout_is_the_candle_under_the_pointer(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = with_days(dir.path(), None, cx).await;
    let (last, tenth) = (app.candle(0, cx), app.candle(10, cx));
    assert!(app.readout(cx).starts_with("O 1000.00"));
    assert_eq!(app.open_at(tenth, cx), "990.00");
    assert_eq!(app.open_at(last, cx), "1000.00");
    app.open_at(tenth, cx);
    // Off the chart it is the last one's again.
    let out = gpui_kit::point(px(1.), px(1.));
    assert_eq!(app.open_at(out, cx), "1000.00");
}

#[gpui_kit::test]
async fn a_chart_pans_zooms_and_comes_back(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = with_days(dir.path(), None, cx).await;
    let (last, tenth) = (app.candle(0, cx), app.candle(10, cx));
    app.drags(160., cx);
    assert_eq!(app.open_at(last, cx), "980.00");
    // A sideways scroll pans too.
    app.scrolls(-80., 3., cx);
    assert_eq!(app.open_at(last, cx), "990.00");
    let middle = app.plot(cx).center();
    let under = app.open_at(middle, cx);
    app.scrolls(0., 60., cx);
    assert_eq!(app.open_at(middle, cx), under, "zooms at the pointer");
    assert_ne!(app.open_at(last, cx), "990.00");
    // Beyond the plot's edge a drag goes on, and ends with the button.
    app.drags(3000., cx);
    app.points_at(tenth, cx);
    let at = app.open_at(last, cx);
    app.points_at(tenth, cx);
    assert_eq!(app.open_at(last, cx), at);
    cx.update_window(app.window, |_, window, cx| window.double_click("plot", cx))
        .unwrap();
    assert_eq!(app.open_at(last, cx), "1000.00");
    assert_eq!(app.open_at(tenth, cx), "990.00");
}

#[gpui_kit::test]
async fn a_new_candle_moves_only_a_chart_at_the_latest(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_infy(dir.path(), cx).await;
    app.click("1D", cx);
    app.chart_asks(INFY, cx);
    app.chart_gets(DAY, days(900, "2026-12-27", None), cx);
    let last = app.candle(0, cx);
    assert_eq!(app.open_at(last, cx), "1000.00");
    app.chart_hears(tick("10:00:31", "1234", 50), cx);
    assert_eq!(app.open_at(last, cx), "1234.00");

    app.click("5m", cx);
    app.chart_asks(INFY, cx);
    app.click("1D", cx);
    app.chart_gets(DAY, days(900, "2026-12-27", None), cx);
    assert_eq!(app.open_at(last, cx), "1234.00", "the last price is known");
}

#[gpui_kit::test]
async fn a_chart_panned_back_keeps_its_place(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_infy(dir.path(), cx).await;
    app.click("1D", cx);
    app.chart_asks(INFY, cx);
    app.chart_gets(DAY, days(900, "2026-12-27", None), cx);
    let last = app.candle(0, cx);
    app.drags(160., cx);
    assert_eq!(app.open_at(last, cx), "980.00");
    app.chart_hears(tick("10:00:31", "1234", 50), cx);
    assert_eq!(app.open_at(last, cx), "980.00");
}

#[gpui_kit::test]
async fn older_pages_are_loaded_as_they_are_needed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_days(dir.path(), Some("2024-07-12"), cx).await;
    app.charts_ask_nothing(cx);
    let last = app.candle(0, cx);
    for _ in 0..8 {
        app.drags(790., cx);
    }
    let older = format!("{DAY}&end_date=2024-07-12");
    let ask = app.chart_asks(&older, cx);
    app.drags(50., cx);
    app.charts_ask_nothing(cx);
    let at = app.open_at(last, cx);
    // It fails, and is asked for again after 5 s.
    ask.answer
        .send(refusal(502, "broker_unavailable", "no answer"))
        .unwrap();
    app.waits(4, cx);
    app.charts_ask_nothing(cx);
    app.waits(1, cx);
    app.chart_gets(&older, days(50, "2024-07-12", None), cx);
    assert_eq!(app.open_at(last, cx), at, "the candles stay in place");
    app.waits(600, cx);
    app.drags(790., cx);
    app.charts_ask_nothing(cx);
}

#[gpui_kit::test]
async fn an_empty_page_is_not_the_end(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_infy(dir.path(), cx).await;
    app.chart_gets(INFY, page(&[], Some("2026-12-20")), cx);
    assert_eq!(app.chart_note(cx).unwrap(), "Loading…");
    let older = format!("{INFY}&end_date=2026-12-20");
    app.chart_gets(&older, page(&[], Some("2026-12-10")), cx);
    let older = format!("{INFY}&end_date=2026-12-10");
    app.chart_gets(&older, page(&[], None), cx);
    let note = app.chart_note(cx).unwrap();
    assert_eq!(note, "No candles for this symbol");
}

#[gpui_kit::test]
async fn another_symbol_drops_an_older_page(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_infy(dir.path(), cx).await;
    app.chart_gets(INFY, page(&[("10:00", 100)], Some("2026-12-20")), cx);
    let older = app.chart_asks(&format!("{INFY}&end_date=2026-12-20"), cx);
    app.choose("TCS", cx);
    let tcs = INFY.replace("INFY", "TCS");
    app.chart_gets(&tcs, page(&[("10:00", 7)], None), cx);
    older.answer.send(days(900, "2026-12-20", None)).ok();
    app.charts_ask_nothing(cx);
    let first = app.candle(1, cx);
    assert_eq!(app.open_at(first, cx), "7.00", "there is one candle");
}

impl TestApp {
    fn readouts(&self, cx: &mut TestAppContext) -> Vec<String> {
        self.draw(cx);
        cx.update_window(self.window, |_, window, _| {
            let all = window.find_all("readout");
            all.iter().map(|one| one.label().unwrap().into()).collect()
        })
        .unwrap()
    }

    fn plots(&self, cx: &mut TestAppContext) -> Vec<gpui_kit::Bounds<gpui_kit::Pixels>> {
        self.draw(cx);
        cx.update_window(self.window, |_, window, _| {
            window.find_all("plot").iter().map(|p| p.bounds()).collect()
        })
        .unwrap()
    }

    fn drags_chart(&self, at: usize, by: f32, cx: &mut TestAppContext) {
        let from = self.plots(cx)[at].center();
        cx.update_window(self.window, |_, window, cx| {
            window.drag(from, gpui_kit::point(from.x + px(by), from.y), cx);
        })
        .unwrap();
        self.draw(cx);
    }

    /// The time in view of each chart.
    fn stretches(&self, cx: &TestAppContext) -> Vec<Option<Stretch>> {
        let charts = self.charts(cx);
        let chart = |w: &Entity<Widget>| w.read_with(cx, |w, _| w.chart().unwrap());
        let charts = charts.iter().map(chart);
        charts
            .map(|c| c.read_with(cx, |c, _| c.stretch()))
            .collect()
    }

    /// Clicks an interval in one chart.
    fn clicks_interval(&self, at: usize, title: &str, cx: &mut TestAppContext) {
        self.draw(cx);
        cx.update_window(self.window, |_, window, cx| {
            let button = window.find_all_by_label(title)[at].bounds();
            click(window, button.center(), cx);
        })
        .unwrap();
        self.draw(cx);
    }
}

/// Two charts with INFY's daily candles, the second one active.
async fn with_two(dir: &Path, older: Option<&str>, cx: &mut TestAppContext) -> TestApp {
    let mut app = with_days(dir, None, cx).await;
    app.add(Chart, cx);
    app.chart_asks(INFY, cx);
    app.clicks_interval(1, "1D", cx);
    app.chart_gets(DAY, days(900, "2026-12-28", older), cx);
    app
}

#[gpui_kit::test]
async fn the_others_show_the_same_time(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = with_two(dir.path(), None, cx).await;
    let before = app.stretches(cx);
    app.drags_chart(1, 160., cx);
    let after = app.stretches(cx);
    assert_ne!(after[1], before[1]);
    let End::At(end) = after[1].unwrap().end else {
        panic!("panned back")
    };
    let Some(Stretch {
        end: End::At(other),
        ..
    }) = after[0]
    else {
        panic!("it went along")
    };
    assert!((end - other).num_minutes().abs() < 5);

    app.toggles("Time range", cx);
    app.drags_chart(0, 160., cx);
    assert_eq!(app.stretches(cx)[1], after[1]);
    assert_ne!(app.stretches(cx)[0], after[0]);
}

#[gpui_kit::test]
async fn a_chart_behind_the_others_loads_what_they_show(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_two(dir.path(), None, cx).await;
    // The first chart has less than the second one shows soon.
    app.clicks_interval(0, "1h", cx);
    let hour = INFY.replace("5m", "1h");
    let few = [("2026-12-25", 1), ("2026-12-28", 2)];
    app.chart_gets(&hour, page(&few, Some("2026-12-24")), cx);
    let older = format!("{hour}&end_date=2026-12-24");
    app.chart_gets(&older, days(600, "2026-12-24", Some("2025-05-03")), cx);
    app.charts_ask_nothing(cx);
    app.drags_chart(1, 790., cx);
    for _ in 0..7 {
        app.drags_chart(1, 790., cx);
    }
    let older = format!("{hour}&end_date=2025-05-03");
    app.chart_gets(&older, days(600, "2025-05-03", None), cx);
    let [Some(first), Some(second)] = app.stretches(cx)[..] else {
        panic!("two charts")
    };
    let (End::At(first), End::At(second)) = (first.end, second.end) else {
        panic!("both are panned back")
    };
    assert!((first - second).num_days().abs() <= 1, "{first} {second}");
}

#[gpui_kit::test]
async fn the_crosshair_is_in_every_chart(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = with_two(dir.path(), None, cx).await;
    let latest = app.readouts(cx);
    let plot = app.plots(cx)[1];
    let axis = px(crate::chart::draw::PRICE_AXIS);
    let right = plot.origin.x + plot.size.width - axis;
    let tenth = gpui_kit::point(right - px(14.5 * 8.), plot.center().y);
    app.points_at(tenth, cx);
    let both = app.readouts(cx);
    assert!(both[1].starts_with("O 990.00"));
    assert_eq!(both[0], both[1]);
    let crosses = |cx: &TestAppContext| {
        let charts = app.charts(cx);
        let cross = |w: &Entity<Widget>| {
            let chart = w.read_with(cx, |w, _| w.chart().unwrap());
            chart.read_with(cx, |c, _| c.cross())
        };
        charts.iter().map(cross).collect::<Vec<_>>()
    };
    assert_eq!(crosses(cx)[0].price, crosses(cx)[1].price);
    app.points_at(gpui_kit::point(px(1.), px(1.)), cx);
    assert_eq!(app.readouts(cx), latest);

    app.points_at(tenth, cx);
    app.toggles("Crosshair", cx);
    app.points_at(tenth, cx);
    assert_eq!(app.readouts(cx)[0], latest[0]);
}

#[gpui_kit::test]
async fn a_price_is_marked_only_for_the_same_symbol(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_two(dir.path(), None, cx).await;
    app.choose("TCS", cx);
    let tcs = DAY.replace("INFY", "TCS");
    app.chart_gets(&tcs, days(900, "2026-12-28", None), cx);
    let at = app.plots(cx)[1].center();
    app.points_at(at, cx);
    let chart = app.charts(cx)[0].read_with(cx, |w, _| w.chart().unwrap());
    let cross = chart.read_with(cx, |c, _| c.cross());
    assert!(cross.candle.is_some());
    assert_eq!(cross.price, None);
}

#[gpui_kit::test]
async fn interval_sync_gives_every_chart_one_interval(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_infy(dir.path(), cx).await;
    app.add(Chart, cx);
    for _ in 0..2 {
        app.chart_asks(INFY, cx);
    }
    app.clicks_interval(1, "1h", cx);
    let hour = INFY.replace("5m", "1h");
    app.chart_asks(&hour, cx);
    app.charts_ask_nothing(cx);
    // Turned on, the active one's goes to the other.
    app.toggles("Interval", cx);
    app.chart_asks(&hour, cx);
    app.charts_ask_nothing(cx);
    app.clicks_interval(0, "1D", cx);
    for _ in 0..2 {
        app.chart_asks(DAY, cx);
    }
    app.toggles("Interval", cx);
    app.clicks_interval(0, "1m", cx);
    app.chart_asks(&INFY.replace("5m", "1m"), cx);
    app.charts_ask_nothing(cx);
}

#[gpui_kit::test]
async fn a_blank_chart_gives_no_interval(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_app(dir.path(), cx).await;
    app.connect(calm(), cx);
    app.add(Chart, cx);
    app.choose("INFY", cx);
    app.chart_asks(INFY, cx);
    app.clicks_interval(1, "1h", cx);
    app.chart_asks(&INFY.replace("5m", "1h"), cx);
    // The blank one becomes active, at 5m.
    app.clicks_interval(0, "5m", cx);
    assert_eq!(cx.update(|cx| crate::charts::symbol(cx)), None);
    app.toggles("Interval", cx);
    app.charts_ask_nothing(cx);
    let blank = cx.update(|cx| crate::charts::active(cx).unwrap().read(cx).chart());
    let interval = blank.unwrap().read_with(cx, |chart, _| chart.interval());
    assert_eq!(interval.to_string(), "1h");
}

#[gpui_kit::test]
async fn chart_sync_comes_back_after_a_restart(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    let first = Sync {
        symbol: false,
        interval: false,
        crosshair: true,
        time: true,
    };
    assert_eq!(cx.update(|cx| charts::sync(cx)), first);
    app.add(Chart, cx);
    app.toggles("Interval", cx);
    app.toggles("Crosshair", cx);
    app.quit(cx);

    let app = open_app(dir.path(), cx).await;
    let now = Sync {
        interval: true,
        crosshair: false,
        ..first
    };
    assert_eq!(cx.update(|cx| charts::sync(cx)), now);
    app.quit(cx);

    // Saved before there was more than symbol sync.
    let path = dir.path().join("layout.json");
    let saved = std::fs::read(&path).unwrap();
    let mut saved: serde_json::Value = serde_json::from_slice(&saved).unwrap();
    for name in ["sync_interval", "sync_crosshair", "sync_time"] {
        saved.as_object_mut().unwrap().remove(name).unwrap();
    }
    saved["sync_symbol"] = true.into();
    std::fs::write(&path, saved.to_string()).unwrap();
    open_app(dir.path(), cx).await;
    let old = Sync {
        symbol: true,
        ..first
    };
    assert_eq!(cx.update(|cx| charts::sync(cx)), old);
}

#[gpui_kit::test]
async fn a_login_loads_a_chart_that_has_candles(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_infy(dir.path(), cx).await;
    app.chart_gets(INFY, page(&[("09:55", 100)], None), cx);
    app.say(with_session(calm(), "nuvama", Session::Expired), cx);
    app.charts_ask_nothing(cx);
    app.say(calm(), cx);
    app.chart_gets(INFY, page(&[("09:55", 100), ("10:00", 101)], None), cx);
    app.say(calm(), cx);
    app.charts_ask_nothing(cx);
}

#[gpui_kit::test]
async fn a_chart_catches_up_after_a_sleep(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_infy(dir.path(), cx).await;
    app.chart_gets(INFY, page(&[("10:00", 100)], None), cx);
    app.chart_hears(tick("10:00:31", "100", 50), cx);
    // Timers stand still meanwhile.
    clock("13:00:30", cx);
    app.chart_hears(tick("13:00:30", "120", 900_050), cx);
    assert!(app.readout(cx).ends_with("V 0"), "{}", app.readout(cx));
    let gone = page(&[("12:55", 118), ("13:00", 119)], Some("2026-12-20"));
    app.chart_gets(INFY, gone, cx);
    assert!(app.readout(cx).starts_with("O 119.00"));

    // Also without a tick, once it is seen again.
    app.chart_asks(&format!("{INFY}&end_date=2026-12-20"), cx);
    clock("18:00:00", cx);
    app.points_at(gpui_kit::point(px(1.), px(1.)), cx);
    let at = app.candle(0, cx);
    app.points_at(at, cx);
    app.chart_asks(INFY, cx);
}

#[gpui_kit::test]
async fn after_a_gap_a_chart_starts_again(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_days(dir.path(), None, cx).await;
    let last = app.candle(0, cx);
    app.drags(160., cx);
    assert_eq!(app.open_at(last, cx), "980.00");
    app.chart_hears(Report::Status(Status::Reconnecting), cx);
    clock("10:00:30", cx);
    app.connect(calm(), cx);
    let page = days(3, "2027-02-01", Some("2027-01-29"));
    app.chart_gets(DAY, page, cx);
    assert_eq!(app.open_at(last, cx), "1000.00", "at the latest candle");
    // What is missing in between is asked for, though the old pages had
    // come to their end.
    app.chart_asks(&format!("{DAY}&end_date=2027-01-29"), cx);
}

#[gpui_kit::test]
async fn a_page_asked_for_before_a_candle_ended_is_not_its_last(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_infy(dir.path(), cx).await;
    clock("10:04:59", cx);
    app.click("1m", cx);
    app.chart_asks(INFY, cx);
    app.chart_asks(&INFY.replace("5m", "1m"), cx);
    app.click("5m", cx);
    let ask = app.chart_asks(INFY, cx);
    clock("10:05:00", cx);
    ask.answer.send(page(&[("10:00", 100)], None)).unwrap();
    app.charts_ask_nothing(cx);
    app.waits(1, cx);
    app.chart_gets(INFY, page(&[("10:00", 101)], None), cx);
    app.waits(298, cx);
    app.charts_ask_nothing(cx);
}

#[gpui_kit::test]
async fn a_drag_goes_on_over_another_chart(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = with_two(dir.path(), None, cx).await;
    app.toggles("Time range", cx);
    let (first, second) = (app.plots(cx)[0], app.plots(cx)[1]);
    let by = (second.center().x - first.center().x).as_f32();
    let before = app.stretches(cx)[0].unwrap();
    app.drags_chart(0, by, cx);
    let End::At(end) = app.stretches(cx)[0].unwrap().end else {
        panic!("panned back")
    };
    // 8 points a day, from 4 days after the last candle.
    let days = f64::from(by / 8.) - 4.;
    let last: chrono::DateTime<chrono::Utc> = "2026-12-29T00:00:00Z".parse().unwrap();
    let went = (last - end).num_hours() as f64 / 24.;
    assert!(
        (went - days).abs() < 1.,
        "{went} of {days}, from {before:?}"
    );
}

#[gpui_kit::test]
async fn a_new_chart_has_the_interval_of_the_others(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_infy(dir.path(), cx).await;
    app.chart_asks(INFY, cx);
    app.add(Chart, cx);
    app.chart_asks(INFY, cx);
    app.toggles("Interval", cx);
    app.clicks_interval(0, "1h", cx);
    let hour = INFY.replace("5m", "1h");
    for _ in 0..2 {
        app.chart_asks(&hour, cx);
    }
    app.add(Chart, cx);
    app.chart_asks(&hour, cx);
    app.charts_ask_nothing(cx);
}

#[gpui_kit::test]
async fn a_failing_older_page_is_said(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_infy(dir.path(), cx).await;
    app.chart_gets(INFY, page(&[("10:00", 100)], Some("2026-12-20")), cx);
    let older = format!("{INFY}&end_date=2026-12-20");
    let fails = refusal(502, "broker_unavailable", "no answer");
    app.chart_gets(&older, fails, cx);
    assert_eq!(app.chart_note(cx).unwrap(), "History unavailable");
    app.waits(5, cx);
    assert_eq!(app.chart_note(cx).unwrap(), "History unavailable");
    app.chart_gets(&older, page(&[], None), cx);
    assert_eq!(app.chart_note(cx), None);
}

#[gpui_kit::test]
async fn every_chart_has_the_sync_menu_once_there_are_two(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    let icons = |window: AnyWindowHandle, cx: &mut TestAppContext| {
        app.draw(cx);
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.find_all("chart-sync").len()
        })
        .unwrap()
    };
    assert_eq!(icons(app.window, cx), 0);
    app.add(Chart, cx);
    assert_eq!(icons(app.window, cx), 2);
    // In a window of its own too, and what it changes there is saved.
    cx.update_window(app.window, |_, window, cx| {
        let button = window.find_all_by_label("Pop out Chart")[0].bounds();
        click(window, button.center(), cx);
    })
    .unwrap();
    app.draw(cx);
    let window = app.popped(Chart, cx).expect("a window of its own");
    assert_eq!((icons(app.window, cx), icons(window, cx)), (1, 1));
    for name in ["chart-sync", "Interval"] {
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let at = match name {
                "chart-sync" => window.find(name).bounds(),
                label => window.find_by_label(label).bounds(),
            };
            click(window, at.center(), cx);
        })
        .unwrap();
        app.draw(cx);
    }
    assert!(cx.update(|cx| charts::sync(cx)).interval);
    app.waits(5, cx);
    let saved = std::fs::read_to_string(dir.path().join("layout.json")).unwrap();
    let saved: serde_json::Value = serde_json::from_str(&saved).unwrap();
    assert_eq!(saved["sync_interval"], true);
}

#[gpui_kit::test]
async fn candles_that_ended_while_it_slept_before_the_open_are_asked_for(cx: &mut TestAppContext) {
    // In the session, and after it.
    for woken in ["10:02:00", "18:00:00"] {
        let dir = tempfile::tempdir().unwrap();
        let mut app = open_app(dir.path(), cx).await;
        clock("08:00:00", cx);
        app.connect(calm(), cx);
        app.choose("INFY", cx);
        app.chart_gets(INFY, page(&[("2026-12-25", 100)], None), cx);
        app.waits(600, cx);
        app.charts_ask_nothing(cx);
        clock(woken, cx);
        let at = app.candle(0, cx);
        app.points_at(at, cx);
        app.chart_asks(INFY, cx);
        app.quit(cx);
    }
}

#[gpui_kit::test]
async fn a_chart_first_seen_later_shows_the_time_of_the_others(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = with_two(dir.path(), None, cx).await;
    cx.update_window(app.window, |_, window, cx| {
        let tabs = window.find_all(0usize);
        let (from, onto) = (tabs[2].bounds(), window.find_all("chart")[0].bounds());
        window.drag(from.center(), onto.center(), cx);
    })
    .unwrap();
    app.draw(cx);
    assert_eq!(app.plots(cx).len(), 1, "one behind the other");
    app.add(Chart, cx);
    app.quit(cx);

    let mut app = open_app(dir.path(), cx).await;
    app.connect(calm(), cx);
    for _ in 0..3 {
        app.asks_nothing(cx);
        let ask = app.engine.history.pop_front().expect("one for each chart");
        ask.answer.send(days(900, "2026-12-28", None)).unwrap();
    }
    let last = app.plots(cx).len() - 1;
    app.drags_chart(last, 160., cx);
    // In front now, for the first time.
    cx.update_window(app.window, |_, window, cx| {
        let tab = window.find_all(0usize)[1].bounds();
        click(window, tab.center(), cx);
    })
    .unwrap();
    let ends: Vec<_> = app.stretches(cx).iter().map(|s| s.unwrap().end).collect();
    let late = ends.iter().filter(|end| matches!(end, End::Latest(_)));
    assert_eq!(late.count(), 0, "{ends:?}");
}

#[gpui_kit::test]
async fn turned_off_time_sync_moves_nothing_later(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_two(dir.path(), None, cx).await;
    app.clicks_interval(0, "1h", cx);
    let hour = INFY.replace("5m", "1h");
    let few = [("2026-12-25", 1), ("2026-12-28", 2)];
    app.chart_gets(&hour, page(&few, Some("2026-12-24")), cx);
    let older = app.chart_asks(&format!("{hour}&end_date=2026-12-24"), cx);
    app.drags_chart(1, 400., cx);
    app.toggles("Time range", cx);
    let before = app.stretches(cx)[0].unwrap();
    older.answer.send(days(600, "2026-12-24", None)).unwrap();
    app.draw(cx);
    let after = app.stretches(cx)[0].unwrap();
    assert_eq!(after.end, before.end);
}

impl TestApp {
    /// Clicks into the box for minutes of one chart, and types there.
    fn types_minutes(&self, at: usize, text: &str, cx: &mut TestAppContext) {
        in_front(self.window, cx);
        cx.update_window(self.window, |_, window, cx| {
            let day = window.find_all_by_label("1D")[at].bounds();
            let in_box = gpui_kit::point(day.right() + px(20.), day.center().y);
            click(window, in_box, cx);
        })
        .unwrap();
        self.draw(cx);
        cx.update_window(self.window, |_, window, cx| window.input(text, cx))
            .unwrap();
        self.draw(cx);
    }

    /// What the box for minutes shows of the first chart's interval.
    fn minutes(&self, cx: &mut TestAppContext) -> String {
        said(self.window, "minutes", cx).expect("the box")
    }

    fn minutes_hint(&self, cx: &mut TestAppContext) -> Option<String> {
        said(self.window, "minutes-hint", cx)
    }
}

/// Only the window in front tells a box that it is clicked into or left.
fn in_front(window: AnyWindowHandle, cx: &mut TestAppContext) {
    cx.update_window(window, |_, window, cx| {
        window.activate_window();
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
}

/// The label of a part of a window, if it is there.
fn said(window: AnyWindowHandle, id: &'static str, cx: &mut TestAppContext) -> Option<String> {
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let part = window.try_find(id)?;
        Some(part.label().unwrap().to_owned())
    })
    .unwrap()
}

#[gpui_kit::test]
async fn typed_minutes_are_shown_and_saved(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_infy(dir.path(), cx).await;
    app.chart_asks(INFY, cx);
    assert_eq!(app.minutes(cx), "Minutes");
    app.types_minutes(0, "75", cx);
    app.charts_ask_nothing(cx);
    app.press("enter", cx);
    let long = INFY.replace("5m", "75m");
    app.chart_asks(&long, cx);
    assert_eq!(app.minutes(cx), "Minutes 75m");
    // The box is empty again for the next one.
    app.types_minutes(0, "3", cx);
    app.press("enter", cx);
    app.chart_asks(&INFY.replace("5m", "3m"), cx);
    app.types_minutes(0, "75m", cx);
    app.press("enter", cx);
    app.chart_asks(&long, cx);
    app.waits(5, cx);
    app.quit(cx);

    let mut app = open_app(dir.path(), cx).await;
    app.connect(calm(), cx);
    app.chart_asks(&long, cx);
    assert_eq!(app.minutes(cx), "Minutes 75m");
}

#[gpui_kit::test]
async fn minutes_a_button_has_select_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_infy(dir.path(), cx).await;
    app.chart_asks(INFY, cx);
    app.types_minutes(0, "60", cx);
    app.press("enter", cx);
    app.chart_asks(&INFY.replace("5m", "1h"), cx);
    assert_eq!(app.minutes(cx), "Minutes");
    app.types_minutes(0, "3", cx);
    app.press("enter", cx);
    app.chart_asks(&INFY.replace("5m", "3m"), cx);
    app.click("5m", cx);
    app.chart_asks(INFY, cx);
    assert_eq!(app.minutes(cx), "Minutes");
    // The one it has already changes nothing, and the box is ready again.
    app.types_minutes(0, "5", cx);
    app.press("enter", cx);
    app.types_minutes(0, "400", cx);
    app.charts_ask_nothing(cx);
    assert_eq!(app.minutes_hint(cx).unwrap(), "1 to 375 minutes");
}

#[gpui_kit::test]
async fn minutes_it_cannot_show_are_refused(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_infy(dir.path(), cx).await;
    app.chart_asks(INFY, cx);
    for wrong in ["376", "0", "abc"] {
        app.types_minutes(0, wrong, cx);
        let hint = app.minutes_hint(cx);
        assert_eq!(hint.as_deref(), Some("1 to 375 minutes"), "{wrong}");
        app.press("enter", cx);
        app.charts_ask_nothing(cx);
        app.press("escape", cx);
        assert_eq!(app.minutes_hint(cx), None, "{wrong}");
    }
    // Leaving the box forgets it as well, and an empty one is not wrong.
    app.types_minutes(0, "376", cx);
    let plot = app.plot(cx);
    cx.update_window(app.window, |_, window, cx| click(window, plot.center(), cx))
        .unwrap();
    app.draw(cx);
    assert_eq!(app.minutes_hint(cx), None);
    app.types_minutes(0, "", cx);
    app.press("enter", cx);
    assert_eq!(app.minutes_hint(cx), None);
    app.charts_ask_nothing(cx);
}

#[gpui_kit::test]
async fn futures_trade_for_longer(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_infy(dir.path(), cx).await;
    app.chart_asks(INFY, cx);
    let future = InstrumentKey::new(prism_core::Exchange::Nfo, "NIFTY28JAN27FUT");
    cx.update(|cx| crate::charts::choose(&future, cx));
    let path = "/api/v1/history?symbol=NIFTY28JAN27FUT&exchange=NFO&interval=5m";
    app.chart_asks(path, cx);
    app.types_minutes(0, "391", cx);
    assert_eq!(app.minutes_hint(cx).unwrap(), "1 to 390 minutes");
    app.press("escape", cx);
    app.types_minutes(0, "390", cx);
    app.press("enter", cx);
    app.chart_asks(&path.replace("5m", "390m"), cx);
}

#[gpui_kit::test]
async fn interval_sync_takes_typed_minutes(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_infy(dir.path(), cx).await;
    app.add(Chart, cx);
    for _ in 0..2 {
        app.chart_asks(INFY, cx);
    }
    app.toggles("Interval", cx);
    app.types_minutes(1, "75", cx);
    app.press("enter", cx);
    for _ in 0..2 {
        app.chart_asks(&INFY.replace("5m", "75m"), cx);
    }
    app.draw(cx);
    let boxes = cx.update_window(app.window, |_, window, _| {
        window.find_all_by_label("Minutes 75m").len()
    });
    assert_eq!(boxes.unwrap(), 2);
}

#[gpui_kit::test]
async fn minutes_are_typed_in_a_popped_out_chart(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_infy(dir.path(), cx).await;
    app.chart_asks(INFY, cx);
    app.types_minutes(0, "75", cx);
    app.press("enter", cx);
    app.chart_asks(&INFY.replace("5m", "75m"), cx);
    let window = app.pop_out(Chart, cx);
    assert_eq!(said(window, "minutes", cx).unwrap(), "Minutes 75m");
    in_front(window, cx);
    cx.update_window(window, |_, window, cx| {
        let at = window.find("minutes").bounds().center();
        click(window, at, cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(window, |_, window, cx| {
        window.input("3", cx);
        window.press("enter", cx);
    })
    .unwrap();
    app.chart_asks(&INFY.replace("5m", "3m"), cx);
}

#[gpui_kit::test]
async fn a_chart_of_typed_minutes_moves_alone(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_two(dir.path(), None, cx).await;
    app.types_minutes(1, "75", cx);
    app.press("enter", cx);
    let long = INFY.replace("5m", "75m");
    app.chart_gets(&long, days(900, "2026-12-28", None), cx);
    let before = app.stretches(cx);
    app.drags_chart(1, 160., cx);
    let after = app.stretches(cx);
    assert_ne!(after[1], before[1]);
    assert_eq!(after[0], before[0], "the other stays");
    // Nor does it go along with the others.
    app.drags_chart(0, 320., cx);
    assert_ne!(app.stretches(cx)[0], after[0]);
    assert_eq!(app.stretches(cx)[1], after[1]);

    // On a button's interval it is one of them again.
    app.clicks_interval(1, "1D", cx);
    app.chart_gets(DAY, days(900, "2026-12-28", None), cx);
    let before = app.stretches(cx);
    app.drags_chart(1, 480., cx);
    assert_ne!(app.stretches(cx)[0], before[0]);
}

#[gpui_kit::test]
async fn the_kill_switch_keys_work_from_the_minutes_box(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_infy(dir.path(), cx).await;
    app.chart_asks(INFY, cx);
    let keys = match cfg!(target_os = "macos") {
        true => "cmd-shift-k",
        false => "ctrl-shift-k",
    };
    let pressed = |app: &mut TestApp, cx: &mut TestAppContext| {
        app.press(keys, cx);
        let ask = app.engine.asked().expect("the kill switch");
        assert_eq!(ask.path, "/api/v1/killswitch");
    };
    app.types_minutes(0, "75", cx);
    pressed(&mut app, cx);
    // The box that had the keyboard is gone.
    app.press("enter", cx);
    app.chart_asks(&INFY.replace("5m", "75m"), cx);
    pressed(&mut app, cx);
    app.types_minutes(0, "3", cx);
    app.press("escape", cx);
    pressed(&mut app, cx);
}

#[gpui_kit::test]
async fn nothing_moves_under_the_pointer_while_minutes_are_typed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_infy(dir.path(), cx).await;
    app.chart_gets(INFY, page(&[("10:00", 100)], None), cx);
    let window = app.pop_out(Chart, cx);
    for width in [320., 360., 400., 440., 480., 640.] {
        cx.simulate_window_resize(window, size(px(width), px(360.)));
        in_front(window, cx);
        let places = |cx: &mut TestAppContext| {
            cx.update_window(window, |_, window, cx| {
                window.render_frame(cx);
                let button = window.find_by_label("1D").bounds();
                (button, window.find("minutes").bounds())
            })
            .unwrap()
        };
        let before = places(cx);
        cx.update_window(window, |_, window, cx| click(window, before.1.center(), cx))
            .unwrap();
        in_front(window, cx);
        cx.update_window(window, |_, window, cx| window.input("400", cx))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(places(cx), before, "{width} wide");
        assert!(said(window, "minutes-hint", cx).is_some());
        cx.update_window(window, |_, window, cx| window.press("escape", cx))
            .unwrap();
        cx.run_until_parked();
    }
}

#[gpui_kit::test]
async fn only_typed_text_is_judged(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_infy(dir.path(), cx).await;
    app.chart_asks(INFY, cx);
    let future = InstrumentKey::new(prism_core::Exchange::Nfo, "NIFTY28JAN27FUT");
    cx.update(|cx| crate::charts::choose(&future, cx));
    let path = "/api/v1/history?symbol=NIFTY28JAN27FUT&exchange=NFO&interval=5m";
    app.chart_asks(path, cx);
    app.types_minutes(0, "390", cx);
    app.press("enter", cx);
    app.chart_asks(&path.replace("5m", "390m"), cx);
    // More than a share trades in a day, but nobody is typing it.
    cx.update(|cx| crate::charts::choose(&key("INFY"), cx));
    app.chart_asks(&INFY.replace("5m", "390m"), cx);
    assert_eq!(app.minutes(cx), "Minutes 390m");
    assert_eq!(app.minutes_hint(cx), None);
}

#[gpui_kit::test]
async fn the_button_of_the_interval_it_has_ends_typing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_infy(dir.path(), cx).await;
    app.chart_asks(INFY, cx);
    app.types_minutes(0, "400", cx);
    assert!(app.minutes_hint(cx).is_some());
    app.click("5m", cx);
    assert_eq!(app.minutes_hint(cx), None);
    app.types(" 7", cx);
    app.press("enter", cx);
    app.charts_ask_nothing(cx);
}

#[gpui_kit::test]
async fn a_right_click_keeps_what_was_typed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with_infy(dir.path(), cx).await;
    app.chart_asks(INFY, cx);
    app.types_minutes(0, "75", cx);
    let at = cx
        .update_window(app.window, |_, window, _| window.find("minutes").bounds())
        .unwrap()
        .center();
    let mut window = gpui_kit::VisualTestContext::from_window(app.window, cx);
    let none = gpui_kit::Modifiers::default();
    window.simulate_mouse_down(at, gpui_kit::MouseButton::Right, none);
    window.simulate_mouse_up(at, gpui_kit::MouseButton::Right, none);
    app.draw(cx);
    app.press("enter", cx);
    app.chart_asks(&INFY.replace("5m", "75m"), cx);
}
