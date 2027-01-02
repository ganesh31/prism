//! The chart widget, against a stand-in engine.

use std::cell::RefCell;
use std::rc::Rc;

use super::*;
use crate::quotes::{self, Ticked};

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
