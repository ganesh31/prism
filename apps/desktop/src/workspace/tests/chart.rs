//! The chart widget, against a stand-in engine.

use std::cell::RefCell;
use std::rc::Rc;

use super::*;
use crate::chart::clock::TestClock;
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
    app.chart_gets(INFY, page(&[("15:25", 100)], None), cx);
    app.waits(61, cx);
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
