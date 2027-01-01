//! The watchlist widget, against a stand-in engine.

use super::*;
use crate::watchlists;

const PATH: &str = "/api/v1/watchlists";
pub(super) const READ: (&str, &str, Option<serde_json::Value>) = ("GET", PATH, None);

/// The engine's answer with these lists.
pub(super) fn lists(revision: u64, lists: serde_json::Value) -> Answered {
    reply(
        200,
        json!({ "data": { "revision": revision, "lists": lists } }),
    )
}

fn list(id: i64, name: &str, symbols: &[&str]) -> serde_json::Value {
    let symbols: Vec<_> = symbols.iter().map(|s| key(s)).collect();
    json!({ "id": id, "name": name, "symbols": symbols })
}

fn save(
    revision: u64,
    lists: serde_json::Value,
) -> (&'static str, &'static str, Option<serde_json::Value>) {
    (
        "PUT",
        PATH,
        Some(json!({ "revision": revision, "lists": lists })),
    )
}

fn said(revision: u64) -> EngineState {
    EngineState {
        watchlists: revision,
        ..calm()
    }
}

impl TestApp {
    /// Some symbols to choose from, unless there are lists.
    pub(super) fn has_symbols(&self, cx: &mut TestAppContext) {
        let some = ["INFY", "TCS", "HDFCBANK", "RELIANCE", "SBIN"];
        let body = json!({ "data": { "revision": 0, "lists": [list(1, "Some", &some)] } });
        cx.update(|cx| {
            watchlists::the(cx).update(cx, |lists, cx| {
                if lists.lists().is_empty() {
                    lists.read(&body, cx);
                }
            });
        });
        self.draw(cx);
    }

    /// The symbols in the first watchlist drawn, from the top.
    fn rows(&self, cx: &mut TestAppContext) -> Vec<String> {
        self.draw(cx);
        cx.update_window(self.window, |_, window, _| {
            let rows = (0..50usize).map_while(|i| window.try_find(("row", i)));
            rows.map(|row| row.label().unwrap().replace("NSE:", ""))
                .collect()
        })
        .unwrap()
    }

    /// The last price, the change and the change in percent of a row.
    fn numbers(&self, row: usize, cx: &mut TestAppContext) -> [String; 3] {
        self.draw(cx);
        cx.update_window(self.window, |_, window, _| {
            ["last", "change", "percent"]
                .map(|part| window.find((part, row)).label().unwrap().to_owned())
        })
        .unwrap()
    }

    fn picks(&self, item: &str, cx: &mut TestAppContext) {
        self.draw(cx);
        cx.update_window(self.window, |_, window, cx| window.click("list", cx))
            .unwrap();
        self.click(item, cx);
    }

    fn types(&self, text: &str, cx: &mut TestAppContext) {
        cx.update_window(self.window, |_, window, cx| window.input(text, cx))
            .unwrap();
        self.draw(cx);
    }

    /// Clicks into the search box, which is right of the list's name.
    fn searches(&self, text: &str, cx: &mut TestAppContext) {
        self.draw(cx);
        cx.update_window(self.window, |_, window, cx| {
            let name = window.find("list").bounds();
            let widget = window.find("watchlist").bounds();
            let at = gpui_kit::point(widget.right() - px(40.), name.center().y);
            click(window, at, cx);
        })
        .unwrap();
        self.types(text, cx);
    }

    fn wanted(&self) -> Vec<String> {
        let wanted = self.engine.wanted.borrow();
        let mut wanted: Vec<_> = wanted.keys().map(|key| key.symbol.clone()).collect();
        wanted.sort();
        wanted
    }

    /// The engine's lists are now these.
    fn hears(&mut self, revision: u64, now: serde_json::Value, cx: &mut TestAppContext) {
        self.say(said(revision), cx);
        self.answers(READ, lists(revision, now), cx);
    }
}

fn tick(symbol: &str, ltp: &str, close: Option<&str>) -> Report {
    price(symbol, ltp, close, false)
}

fn price(symbol: &str, ltp: &str, close: Option<&str>, replay: bool) -> Report {
    let tick = json!({
        "instrument": key(symbol),
        "ltp": ltp,
        "volume": null,
        "time": "2026-12-30T04:00:00Z",
        "previous_close": close,
    });
    Report::Tick {
        tick: serde_json::from_value(tick).unwrap(),
        replay,
    }
}

async fn with(now: serde_json::Value, dir: &Path, cx: &mut TestAppContext) -> TestApp {
    let mut app = open_app(dir, cx).await;
    app.connect(calm(), cx);
    app.hears(1, now, cx);
    app
}

#[gpui_kit::test]
async fn prices_and_their_change_are_shown(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = with(json!([list(1, "IT", &["INFY", "TCS"])]), dir.path(), cx).await;
    assert_eq!(app.rows(cx), ["INFY", "TCS"]);
    assert_eq!(app.wanted(), ["INFY", "TCS"]);
    assert_eq!(app.numbers(0, cx), ["–", "–", "–"]);
    let send = |tick| app.engine.reports.send(tick).unwrap();
    send(tick("INFY", "1098.4", Some("1088.50")));
    send(tick("TCS", "3000", None));
    assert_eq!(app.numbers(0, cx), ["1098.40", "+9.90", "+0.91%"]);
    assert_eq!(app.numbers(1, cx), ["3000.00", "–", "–"]);
    // Kept while the connection is lost, and gone with a new one.
    app.engine.tell(Status::Reconnecting);
    assert_eq!(app.numbers(0, cx)[0], "1098.40");
    app.engine.tell(Status::Connected);
    assert_eq!(app.numbers(0, cx)[0], "–");
}

#[gpui_kit::test]
async fn a_replayed_price_goes_with_its_replay(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let both = json!([list(1, "IT", &["INFY", "TCS"])]);
    let app = with(both, dir.path(), cx).await;
    let send = |report| app.engine.reports.send(report).unwrap();
    let replaying = |symbol| EngineState {
        replaying: true,
        replayed: Some(key(symbol)),
        ..said(1)
    };
    send(tick("TCS", "3000", None));
    send(price("INFY", "900", None, true));
    app.say(replaying("INFY"), cx);
    assert_eq!(app.numbers(0, cx)[0], "900.00");
    // No live price is known to follow it.
    app.say(said(1), cx);
    assert_eq!(app.numbers(0, cx)[0], "–");
    assert_eq!(app.numbers(1, cx)[0], "3000.00");

    // One replay after another, and a live price that did follow.
    send(price("INFY", "900", None, true));
    send(price("TCS", "2500", None, true));
    app.say(replaying("TCS"), cx);
    assert_eq!(app.numbers(0, cx)[0], "–");
    assert_eq!(app.numbers(1, cx)[0], "2500.00");
    send(tick("TCS", "3001", None));
    app.say(said(1), cx);
    assert_eq!(app.numbers(1, cx)[0], "3001.00");
}

#[gpui_kit::test]
async fn delete_leaves_a_symbol_under_search_results(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with(json!([list(1, "IT", &["INFY", "TCS"])]), dir.path(), cx).await;
    app.choose("TCS", cx);
    app.searches("zzz", cx);
    cx.executor().advance_clock(Duration::from_millis(150));
    let search = ("GET", "/api/v1/search?query=zzz&limit=20", None);
    app.answers(search, reply(200, json!({ "data": [] })), cx);
    assert!(app.sees("Nothing found", cx));
    // Below the text, where the rows were: the keys go there now.
    cx.update_window(app.window, |_, window, cx| {
        let widget = window.find("watchlist").bounds();
        let at = gpui_kit::point(widget.center().x, widget.bottom() - px(20.));
        click(window, at, cx);
    })
    .unwrap();
    app.press("backspace", cx);
    app.press("delete", cx);
    app.asks_nothing(cx);
}

#[gpui_kit::test]
async fn each_watchlist_keeps_its_own_list(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let two = || json!([list(1, "IT", &["INFY"]), list(2, "Banks", &["SBIN"])]);
    let app = with(two(), dir.path(), cx).await;
    app.picks("Banks", cx);
    assert_eq!(app.rows(cx), ["SBIN"]);
    assert_eq!(app.wanted(), ["SBIN"], "only what is shown");
    app.add(Watchlist, cx);
    assert_eq!(
        app.wanted(),
        ["INFY", "SBIN"],
        "the new one shows the first"
    );
    app.quit(cx);

    let app = with(two(), dir.path(), cx).await;
    assert!(app.sees("Watchlist Banks", cx) && app.sees("Watchlist IT", cx));
    assert_eq!(app.wanted(), ["INFY", "SBIN"]);
}

#[gpui_kit::test]
async fn a_symbol_is_found_and_added(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with(json!([list(1, "IT", &["INFY"])]), dir.path(), cx).await;
    app.searches("t&s", cx);
    app.asks_nothing(cx);
    cx.executor().advance_clock(Duration::from_millis(150));
    let found = json!({ "data": [
        { "exchange": "NSE", "symbol": "TCS", "name": "Tata Consultancy" },
        { "exchange": "NSE", "symbol": "INFY", "name": "Infosys" },
    ] });
    let search = ("GET", "/api/v1/search?query=t%26s&limit=20", None);
    app.answers(search, reply(200, found), cx);
    app.click("Add NSE:TCS", cx);
    let after = json!([list(1, "IT", &["INFY", "TCS"])]);
    app.answers(save(1, after.clone()), lists(2, after), cx);
    assert_eq!(app.rows(cx), ["INFY", "TCS"], "back at the list");
    assert_eq!(app.wanted(), ["INFY", "TCS"]);
    // The status that tells of it brings no second reading.
    app.say(said(2), cx);
    app.asks_nothing(cx);
}

#[gpui_kit::test]
async fn delete_removes_the_clicked_symbol(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with(
        json!([list(1, "IT", &["INFY", "TCS", "SBIN"])]),
        dir.path(),
        cx,
    )
    .await;
    app.press("delete", cx);
    app.asks_nothing(cx);
    app.choose("TCS", cx);
    app.press("delete", cx);
    let after = json!([list(1, "IT", &["INFY", "SBIN"])]);
    app.answers(save(1, after.clone()), lists(2, after), cx);
    assert_eq!(app.rows(cx), ["INFY", "SBIN"]);
    // The next one is selected. Refused, it stays, and you hear why.
    app.press("delete", cx);
    let after = json!([list(1, "IT", &["INFY"])]);
    let refused = json!({ "code": "internal_error", "message": "the disk is full" });
    app.answers(save(2, after), reply(500, refused), cx);
    assert_eq!(app.notes(cx), ["Not saved: the disk is full"]);
    assert_eq!(app.rows(cx), ["INFY", "SBIN"]);
}

#[gpui_kit::test]
async fn a_row_is_dragged_to_its_place(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with(
        json!([list(1, "IT", &["INFY", "TCS", "SBIN"])]),
        dir.path(),
        cx,
    )
    .await;
    cx.update_window(app.window, |_, window, cx| {
        window.drag_to(("row", 0usize), ("row", 2usize), cx);
    })
    .unwrap();
    let after = json!([list(1, "IT", &["TCS", "SBIN", "INFY"])]);
    app.answers(save(1, after.clone()), lists(2, after), cx);
    assert_eq!(app.rows(cx), ["TCS", "SBIN", "INFY"]);
    assert_eq!(app.symbols(cx), [None], "a drag chooses nothing");
}

#[gpui_kit::test]
async fn a_change_is_made_again_on_newer_lists(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with(json!([list(1, "IT", &["INFY", "TCS"])]), dir.path(), cx).await;
    app.choose("INFY", cx);
    app.press("delete", cx);
    let after = json!([list(1, "IT", &["TCS"])]);
    let changed = reply(
        409,
        json!({ "code": "watchlists_changed", "message": "again" }),
    );
    app.answers(save(1, after), changed, cx);
    // The engine made its NIFTY 50 list meanwhile.
    let (nifty, it) = (
        list(2, "NIFTY 50", &["SBIN"]),
        list(1, "IT", &["INFY", "TCS"]),
    );
    app.answers(READ, lists(2, json!([nifty, it])), cx);
    let after = json!([nifty, list(1, "IT", &["TCS"])]);
    app.answers(save(2, after.clone()), lists(3, after), cx);
    assert_eq!(app.notes(cx), [""; 0]);
}

#[gpui_kit::test]
async fn lists_are_made_renamed_moved_and_deleted(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let it = || list(1, "IT", &["INFY"]);
    let mut app = with(json!([it()]), dir.path(), cx).await;
    app.picks("New list", cx);
    app.types("Banks", cx);
    app.press("enter", cx);
    let new = json!({ "name": "Banks", "symbols": [] });
    let banks = |name: &str| list(2, name, &[]);
    let after = lists(2, json!([it(), banks("Banks")]));
    app.answers(save(1, json!([it(), new])), after, cx);
    assert!(app.sees("Watchlist Banks", cx), "the new one is shown");
    assert!(app.sees("This list is empty: add a symbol above", cx));

    app.picks("Rename", cx);
    app.types(" 2", cx);
    app.press("enter", cx);
    let after = json!([it(), banks("Banks 2")]);
    app.answers(save(2, after.clone()), lists(3, after), cx);

    app.picks("Move up", cx);
    let after = json!([banks("Banks 2"), it()]);
    app.answers(save(3, after.clone()), lists(4, after), cx);

    app.picks("Delete list", cx);
    let question = app.label("question", cx);
    assert_eq!(question.as_deref(), Some("Delete the watchlist Banks 2?"));
    app.click("Delete", cx);
    app.answers(save(4, json!([it()])), lists(5, json!([it()])), cx);
    assert!(app.sees("Watchlist IT", cx));
    assert_eq!(app.notes(cx), [""; 0]);
}

#[gpui_kit::test]
async fn escape_leaves_the_name_as_it_is(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with(json!([list(1, "IT", &["INFY"])]), dir.path(), cx).await;
    app.picks("Rename", cx);
    app.types("x", cx);
    assert!(!app.sees("Watchlist IT", cx));
    app.press("escape", cx);
    assert!(app.sees("Watchlist IT", cx));
    app.asks_nothing(cx);
}

#[gpui_kit::test]
async fn a_change_without_an_engine_is_refused(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with(json!([list(1, "IT", &["INFY"])]), dir.path(), cx).await;
    app.choose("INFY", cx);
    app.engine.tell(Status::Reconnecting);
    app.draw(cx);
    app.press("delete", cx);
    app.asks_nothing(cx);
    assert_eq!(app.notes(cx), ["Not saved: the engine is not connected"]);
    assert_eq!(app.rows(cx), ["INFY"]);
}

#[gpui_kit::test]
async fn it_says_why_there_are_no_prices(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = with(json!([list(1, "F", &["OLDFUT", "INFY"])]), dir.path(), cx).await;
    let refused = [(key("OLDFUT"), "unknown_symbol".to_owned())];
    let refused = Report::Refused(refused.into());
    app.engine.reports.send(refused).unwrap();
    let old = "Not in today’s symbol list: the contract may have expired";
    assert!(app.sees(old, cx));
    assert_eq!(app.numbers(1, cx)[0], "–");
    // Without a symbol list that says nothing about a contract.
    let none = EngineState {
        symbols: 0,
        symbols_error: Some("no network".into()),
        ..said(1)
    };
    app.say(none, cx);
    assert!(!app.sees(old, cx));
    let why = "The symbol list could not be downloaded: no network";
    assert_eq!(app.label("watchlist-note", cx).as_deref(), Some(why));
    app.say(said(1), cx);
    assert_eq!(app.label("watchlist-note", cx), None);
}

#[gpui_kit::test]
async fn a_failed_save_is_told_after_its_widget_is_gone(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with(json!([list(1, "IT", &["INFY", "TCS"])]), dir.path(), cx).await;
    let popped = app.pop_out(Watchlist, cx);
    cx.update_window(popped, |_, window, cx| {
        window.render_frame(cx);
        let row = window.find(("row", 0usize)).bounds();
        click(window, row.center(), cx);
        window.render_frame(cx);
        window.press("delete", cx);
    })
    .unwrap();
    // Closes the window and puts another watchlist in the dock.
    app.act(cx, |w, window, cx| w.reset(window, cx));
    let refused = json!({ "code": "internal_error", "message": "the disk is full" });
    let after = json!([list(1, "IT", &["TCS"])]);
    app.answers(save(1, after), reply(500, refused), cx);
    assert_eq!(app.notes(cx), ["Not saved: the disk is full"]);
}

#[gpui_kit::test]
async fn it_works_in_its_own_window_and_back(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = with(json!([list(1, "IT", &["INFY"])]), dir.path(), cx).await;
    app.searches("tcs", cx);
    let popped = app.pop_out(Watchlist, cx);
    assert_eq!(app.wanted(), ["INFY"]);
    close(popped, cx);
    // Without a text box of this window it would be drawn without end.
    app.draw(cx);
    cx.executor().advance_clock(Duration::from_millis(150));
    let search = ("GET", "/api/v1/search?query=tcs&limit=20", None);
    app.answers(search, reply(200, json!({ "data": [] })), cx);
    assert!(app.sees("Nothing found", cx));
    app.searches("x", cx);
    cx.executor().advance_clock(Duration::from_millis(150));
    let search = ("GET", "/api/v1/search?query=tcsx&limit=20", None);
    app.answers(search, reply(200, json!({ "data": [] })), cx);
}
