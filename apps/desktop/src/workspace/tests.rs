//! The workspace, driven in windows without a screen.

use std::path::Path;
use std::time::Duration;

use gpui_kit::component::WindowExt as _;
use gpui_kit::component::button::Button;
use gpui_kit::component::dock::{PanelInfo, PanelState};
use gpui_kit::test::{TestQueryExt, TestWindowExt};
use gpui_kit::{AnyWindowHandle, Entity, TestAppContext, Window};
use prism_core::{Exchange, InstrumentKey};
use serde_json::json;
use tokio::sync::{mpsc, watch};

use super::*;
use crate::engine::{self, EngineEvent};
use crate::kind::WidgetKind::*;
use crate::layout::WindowState;
use crate::link::{self, Answered, Ask, Command, Reply, Report, Status, Wanted};
use crate::state::{BrokerRow, EngineState, Session};

mod chart;
mod kill_switch;
mod prices;
mod start;
mod watchlist;

const DEFAULT: &str = "h[(watchlist*) v[(chart*) (orders* positions trades)]]";

/// An open app: its main window and the workspace in it.
struct TestApp {
    window: AnyWindowHandle,
    workspace: Entity<Workspace>,
    engine: Link,
}

/// The other end of the app's link to the engine.
struct Link {
    commands: mpsc::UnboundedReceiver<Command>,
    asks: mpsc::UnboundedReceiver<Ask>,
    /// What the charts asked for, which most tests leave unanswered.
    history: std::collections::VecDeque<Ask>,
    wanted: watch::Receiver<Wanted>,
    reports: mpsc::UnboundedSender<Report>,
}

impl Link {
    fn tell(&self, status: Status) {
        self.reports.send(Report::Status(status)).unwrap();
    }

    /// The next request that is not a chart's, which the test answers.
    fn asked(&mut self) -> Option<Ask> {
        while let Ok(ask) = self.asks.try_recv() {
            if !ask.path.starts_with("/api/v1/history") {
                return Some(ask);
            }
            self.history.push_back(ask);
        }
        None
    }
}

fn link(cx: &mut TestAppContext) -> Link {
    let (commands_tx, commands) = mpsc::unbounded_channel();
    let (wanted_tx, wanted) = watch::channel(Wanted::new());
    let (asks_tx, asks) = mpsc::unbounded_channel();
    let (reports, reports_rx) = mpsc::unbounded_channel();
    cx.update(|cx| engine::attach(commands_tx, asks_tx, wanted_tx, reports_rx, cx));
    Link {
        commands,
        asks,
        history: Default::default(),
        wanted,
        reports,
    }
}

/// The app past its start screen, without a choice or an engine.
async fn open_app(dir: &Path, cx: &mut TestAppContext) -> TestApp {
    let app = open_at_start(dir, cx).await;
    app.act(cx, |w, _, cx| w.go_in(cx));
    app
}

async fn open_at_start(dir: &Path, cx: &mut TestAppContext) -> TestApp {
    let engine = link(cx);
    open_linked(dir, engine, cx).await
}

async fn open_linked(dir: &Path, engine: Link, cx: &mut TestAppContext) -> TestApp {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::widget::register(cx);
        crate::keys::register(cx);
    });
    let task = cx.update(|cx| open(dir.to_path_buf(), cx));
    let (window, workspace) = task.await.unwrap();
    let app = TestApp {
        window,
        workspace,
        engine,
    };
    app.draw(cx);
    app
}

impl TestApp {
    fn act<R>(
        &self,
        cx: &mut TestAppContext,
        f: impl FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>) -> R,
    ) -> R {
        let r = cx
            .update_window(self.window, |_, window, cx| {
                self.workspace.update(cx, |w, cx| f(w, window, cx))
            })
            .unwrap();
        self.draw(cx);
        r
    }

    fn draw(&self, cx: &mut TestAppContext) {
        cx.run_until_parked();
        cx.update_window(self.window, |_, window, cx| window.render_frame(cx))
            .unwrap();
        cx.run_until_parked();
    }

    fn add(&self, kind: WidgetKind, cx: &mut TestAppContext) {
        self.act(cx, |w, window, cx| w.add(kind, window, cx));
    }

    fn kinds(&self, cx: &TestAppContext) -> Vec<WidgetKind> {
        self.workspace.read_with(cx, |w, cx| {
            w.widgets(cx).iter().map(|w| w.read(cx).kind()).collect()
        })
    }

    fn shape(&self, cx: &TestAppContext) -> String {
        self.workspace
            .read_with(cx, |w, cx| shape(&w.layout(cx).dock.center))
    }

    /// How many widgets of this kind are drawn in the main window.
    fn drawn(&self, kind: WidgetKind, cx: &mut TestAppContext) -> usize {
        cx.update_window(self.window, |_, window, _| {
            window.find_all(kind.name()).len()
        })
        .unwrap()
    }

    fn widget(&self, kind: WidgetKind, cx: &TestAppContext) -> Entity<Widget> {
        self.workspace
            .read_with(cx, |w, cx| w.find(kind, cx).expect("an open widget"))
    }

    /// Clicks the pop-out button of a widget that is in front.
    fn pop_out(&self, kind: WidgetKind, cx: &mut TestAppContext) -> AnyWindowHandle {
        cx.update_window(self.window, |_, window, cx| {
            let label = format!("Pop out {}", kind.title());
            let button = window.find_by_label(&label).bounds();
            click(window, button.center(), cx);
        })
        .unwrap();
        self.draw(cx);
        self.popped(kind, cx).expect("a window of its own")
    }

    /// The window a widget is popped out into.
    fn popped(&self, kind: WidgetKind, cx: &TestAppContext) -> Option<AnyWindowHandle> {
        let id = self.widget(kind, cx).entity_id();
        self.workspace
            .read_with(cx, |w, _| w.popouts.get(&id).copied().flatten())
    }

    /// Closes the app as its close button does.
    fn quit(self, cx: &mut TestAppContext) {
        let mut window = gpui_kit::VisualTestContext::from_window(self.window, cx);
        assert!(window.simulate_close());
        // The quit that follows takes every window with it.
        for window in cx.windows() {
            cx.update_window(window, |_, window, _| window.remove_window())
                .unwrap();
        }
        cx.run_until_parked();
    }
}

fn click(window: &mut Window, at: gpui_kit::Point<gpui_kit::Pixels>, cx: &mut gpui_kit::App) {
    window.drag(at, at, cx);
}

/// The arrangement in one line: `h[..]` and `v[..]` are splits, `(..)` tabs
/// with a star on the one in front.
fn shape(state: &PanelState) -> String {
    let children = || state.children.iter().map(shape).collect::<Vec<_>>();
    match &state.info {
        PanelInfo::Stack { axis: 0, .. } => format!("h[{}]", children().join(" ")),
        PanelInfo::Stack { .. } => format!("v[{}]", children().join(" ")),
        PanelInfo::Tabs { active_index } => {
            let mut tabs = children();
            if let Some(front) = tabs.get_mut(*active_index) {
                front.push('*');
            }
            format!("({})", tabs.join(" "))
        }
        PanelInfo::Panel(_) => state.panel_name.clone(),
    }
}

/// Sizes to a tenth of a point: the dock measures them again as it draws.
fn round(state: &mut PanelState) {
    if let PanelInfo::Stack { sizes, .. } = &mut state.info {
        for size in sizes {
            *size = px((size.as_f32() * 10.).round() / 10.);
        }
    }
    state.children.iter_mut().for_each(round);
}

#[gpui_kit::test]
async fn the_default_layout_opens(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    assert_eq!(app.shape(cx), DEFAULT);
    let bounds = |kind: WidgetKind, cx: &mut TestAppContext| {
        cx.update_window(app.window, |_, window, _| window.find(kind.name()).bounds())
            .unwrap()
    };
    let (watchlist, chart, orders) = (bounds(Watchlist, cx), bounds(Chart, cx), bounds(Orders, cx));
    assert!(watchlist.right() <= chart.left());
    assert!(chart.bottom() <= orders.top());
    assert!(chart.size.width > watchlist.size.width);
    assert!(chart.size.height > orders.size.height);
    assert_eq!(app.drawn(Positions, cx), 0, "it is behind the orders tab");
}

#[gpui_kit::test]
async fn a_second_chart_opens_and_a_second_orders_does_not(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    app.add(Chart, cx);
    assert_eq!(
        app.shape(cx),
        "h[(watchlist*) v[(chart*) (orders* positions trades)] (chart*)]"
    );
    assert_eq!(app.drawn(Chart, cx), 2);

    app.add(Trades, cx);
    assert_eq!(
        app.shape(cx),
        "h[(watchlist*) v[(chart*) (orders positions trades*)] (chart*)]"
    );
}

#[gpui_kit::test]
async fn an_added_widget_gets_a_fair_width(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    // A third column gets a third, a fourth one a quarter.
    for columns in [3., 4.] {
        app.add(Chart, cx);
        let (all, charts) = cx
            .update_window(app.window, |_, window, _| {
                let charts = window.find_all("chart");
                let widths = charts.iter().map(|c| c.bounds().size.width.as_f32());
                (
                    window.bounds().size.width.as_f32(),
                    widths.collect::<Vec<_>>(),
                )
            })
            .unwrap();
        let added = charts.last().unwrap() * columns / all;
        assert!((0.9..1.1).contains(&added), "{charts:?} of {all}");
        assert!(charts[0] > all / 5., "{charts:?} of {all}");
    }
}

#[gpui_kit::test]
async fn a_widget_added_beside_rows_gets_half(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    app.act(cx, |w, window, cx| w.close(Watchlist, window, cx));
    app.add(Watchlist, cx);
    assert_eq!(
        app.shape(cx),
        "h[v[(chart*) (orders* positions trades)] (watchlist*)]"
    );
    let [chart, watchlist] = [Chart, Watchlist].map(|kind| {
        cx.update_window(app.window, |_, window, _| window.find(kind.name()).bounds())
            .unwrap()
    });
    assert!((chart.size.width - watchlist.size.width).abs() < px(4.));
    assert!(chart.right() <= watchlist.left());
}

#[gpui_kit::test]
async fn adding_a_widget_leaves_the_other_tabs_alone(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    // Close all but the group of tabs, so it is the first one, with the
    // middle tab in front.
    for kind in [Watchlist, Chart] {
        app.act(cx, |w, window, cx| w.close(kind, window, cx));
    }
    app.add(Positions, cx);
    assert_eq!(app.shape(cx), "h[(orders positions* trades)]");
    app.add(Chart, cx);
    assert_eq!(app.shape(cx), "h[(orders positions* trades) (chart*)]");
}

#[gpui_kit::test]
async fn every_widget_can_be_closed_and_added_again(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    for _ in WidgetKind::ALL {
        cx.update_window(app.window, |_, window, cx| {
            let close = window.find_all_by_label("Close");
            let close = close.first().expect("a close button").bounds();
            click(window, close.center(), cx);
        })
        .unwrap();
        app.draw(cx);
    }
    assert_eq!(app.kinds(cx), []);
    for kind in WidgetKind::ALL {
        app.add(kind, cx);
        assert_eq!(app.drawn(kind, cx), 1, "{kind:?}");
    }
    assert_eq!(app.kinds(cx).len(), 5);
}

#[gpui_kit::test]
async fn dragging_a_title_onto_another_makes_tabs(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    cx.update_window(app.window, |_, window, cx| {
        // Trades is the only third tab.
        let trades = window.find(2usize).bounds().center();
        let chart = window.find("chart").bounds().center();
        window.drag(trades, chart, cx);
    })
    .unwrap();
    app.draw(cx);
    assert_eq!(
        app.shape(cx),
        "h[(watchlist*) v[(chart trades*) (orders* positions)]]"
    );
}

#[gpui_kit::test]
async fn a_layout_comes_back_after_a_restart(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    app.add(Chart, cx);
    app.add(Positions, cx);
    let layout = |app: &TestApp, cx: &TestAppContext| {
        let mut layout = app.workspace.read_with(cx, |w, cx| w.layout(cx));
        round(&mut layout.dock.center);
        layout
    };
    let before = layout(&app, cx);
    app.quit(cx);

    let app = open_app(dir.path(), cx).await;
    assert_eq!(layout(&app, cx), before);
    assert_eq!(app.kinds(cx).len(), 6);
}

#[gpui_kit::test]
async fn a_change_is_saved_without_closing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    app.add(Chart, cx);
    cx.executor().advance_clock(Duration::from_millis(600));
    cx.run_until_parked();
    let saved = crate::layout::load(dir.path())
        .unwrap()
        .expect("a saved layout");
    assert_eq!(shape(&saved.dock.center), app.shape(cx));
}

#[gpui_kit::test]
async fn an_unknown_widget_keeps_its_place(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    let mut layout = app.workspace.read_with(cx, |w, cx| w.layout(cx));
    app.quit(cx);
    let depth = &mut layout.dock.center.children[0].children[0];
    depth.panel_name = "depth".into();
    depth.info = PanelInfo::panel(json!({"levels": 20}));
    crate::layout::save(dir.path(), &layout).unwrap();

    let app = open_app(dir.path(), cx).await;
    app.add(Chart, cx);
    app.quit(cx);
    let saved = crate::layout::load(dir.path()).unwrap().unwrap();
    let depth = &saved.dock.center.children[0].children[0];
    assert_eq!(depth.panel_name, "depth");
    assert_eq!(depth.info, PanelInfo::panel(json!({"levels": 20})));
}

#[gpui_kit::test]
async fn a_widget_that_is_partly_unreadable_keeps_the_rest(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    let mut layout = app.workspace.read_with(cx, |w, cx| w.layout(cx));
    app.quit(cx);
    let chart = &mut layout.dock.center.children[1].children[0].children[0];
    assert_eq!(chart.panel_name, "chart");
    chart.info = PanelInfo::panel(json!({
        "window": "red",
        "symbol": key("INFY"),
        "settings": { "interval": "5m" },
    }));
    crate::layout::save(dir.path(), &layout).unwrap();
    let written = std::fs::read(dir.path().join("layout.json")).unwrap();

    let app = open_app(dir.path(), cx).await;
    assert_eq!(app.shape(cx), DEFAULT);
    let chart = app.widget(Chart, cx);
    assert_eq!(symbol(&chart, cx), Some(key("INFY")));
    app.quit(cx);
    let saved = crate::layout::load(dir.path()).unwrap().unwrap();
    let chart = &saved.dock.center.children[1].children[0].children[0];
    let PanelInfo::Panel(state) = &chart.info else {
        panic!("not a widget: {chart:?}");
    };
    assert_eq!(state["settings"], json!({ "interval": "5m" }));
    let kept = std::fs::read(dir.path().join("layout.old.json")).unwrap();
    assert_eq!(kept, written);
}

#[gpui_kit::test]
async fn a_layout_that_cannot_be_kept_is_not_written_over(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("layout.json");
    std::fs::write(&file, "damaged").unwrap();
    // A directory with something in it can't be replaced by a file.
    std::fs::create_dir_all(dir.path().join("layout.old.json/taken")).unwrap();
    let app = open_app(dir.path(), cx).await;
    assert_eq!(app.shape(cx), DEFAULT);
    app.add(Chart, cx);
    app.quit(cx);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "damaged");
}

#[gpui_kit::test]
async fn reset_restores_the_default(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    app.add(Chart, cx);
    app.act(cx, |w, window, cx| w.close(Watchlist, window, cx));
    app.act(cx, |w, window, cx| w.reset(window, cx));
    assert_eq!(app.shape(cx), DEFAULT);
    assert_eq!(app.kinds(cx), WidgetKind::ALL);
}

#[gpui_kit::test]
async fn the_menu_adds_a_widget(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    cx.update_window(app.window, |_, window, cx| window.click("add-widget", cx))
        .unwrap();
    app.draw(cx);
    cx.update_window(app.window, |_, window, cx| {
        let item = window.find_by_label("Chart").bounds();
        click(window, item.center(), cx);
    })
    .unwrap();
    app.draw(cx);
    assert_eq!(app.drawn(Chart, cx), 2);
}

/// A zoomed widget would hide every other one, and popping it out would leave
/// nothing to click.
#[gpui_kit::test]
async fn a_title_menu_offers_no_zoom(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    cx.update_window(app.window, |_, window, cx| {
        // One on each of the five tabs.
        assert_eq!(window.find_all_by_label("Close").len(), 5);
        let menu = window.find_all("menu")[0].bounds();
        click(window, menu.center(), cx);
    })
    .unwrap();
    app.draw(cx);
    cx.update_window(app.window, |_, window, _| {
        assert_eq!(window.find_all_by_label("Close").len(), 6);
        assert_eq!(window.find_all_by_label("Zoom In").len(), 0);
    })
    .unwrap();
}

/// Content with a state of its own.
struct Counter(usize);

impl Render for Counter {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        Button::new("count")
            .label("Count")
            .on_click(cx.listener(|this, _, _, cx| {
                this.0 += 1;
                cx.notify();
            }))
    }
}

fn count_in(window: AnyWindowHandle, cx: &mut TestAppContext) {
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.click("count", cx);
    })
    .unwrap();
}

/// Closes a popped-out window as its close button does.
fn close(window: AnyWindowHandle, cx: &mut TestAppContext) {
    assert!(gpui_kit::VisualTestContext::from_window(window, cx).simulate_close());
    cx.update_window(window, |_, window, _| window.remove_window())
        .unwrap();
}

#[gpui_kit::test]
async fn a_popped_out_widget_keeps_its_state_and_returns_to_its_place(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    let counter = cx.update(|cx| cx.new(|_| Counter(0)));
    app.widget(Chart, cx)
        .update(cx, |w, _| w.content = counter.clone().into());
    let before = app.workspace.read_with(cx, |w, cx| w.layout(cx));
    count_in(app.window, cx);

    let window = app.pop_out(Chart, cx);
    assert_eq!(app.drawn(Chart, cx), 0);
    count_in(window, cx);
    let state = app.workspace.read_with(cx, |w, cx| w.layout(cx));
    assert_ne!(state, before, "the layout says it is popped out");

    close(window, cx);
    app.draw(cx);
    assert_eq!(app.drawn(Chart, cx), 1);
    count_in(app.window, cx);
    assert_eq!(counter.read_with(cx, |c, _| c.0), 3);
    assert_eq!(app.workspace.read_with(cx, |w, cx| w.layout(cx)), before);
}

#[gpui_kit::test]
async fn popped_out_windows_come_back_after_a_restart(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    let window = app.pop_out(Chart, cx);
    cx.simulate_window_resize(window, size(px(640.), px(360.)));
    let place = cx
        .update_window(window, |_, window, _| window.bounds())
        .unwrap();
    // Closing the main window closes the app, and the chart stays popped out.
    app.quit(cx);

    let app = open_app(dir.path(), cx).await;
    assert_eq!(app.shape(cx), DEFAULT);
    assert_eq!(app.drawn(Chart, cx), 0);
    let window = app.popped(Chart, cx).expect("still popped out");
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.bounds(), place);
        assert_eq!(window.find_all("chart").len(), 1);
    })
    .unwrap();
    close(window, cx);
    app.draw(cx);
    assert_eq!(app.drawn(Chart, cx), 1);
}

#[gpui_kit::test]
async fn a_window_from_a_missing_screen_opens_on_the_main_one(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    app.pop_out(Chart, cx);
    let away = Frame {
        screen: Some("unplugged".into()),
        x: 300.,
        y: 100.,
        width: 700.,
        height: 400.,
        state: WindowState::Normal,
    };
    app.widget(Chart, cx)
        .update(cx, |w, cx| w.set_window(Some(away.clone()), cx));
    app.quit(cx);

    let app = open_app(dir.path(), cx).await;
    let window = app.popped(Chart, cx).expect("still popped out");
    let frame = cx
        .update_window(window, |_, window, cx| place::of(window, None, cx))
        .unwrap();
    assert_eq!((frame.width, frame.height), (700., 400.));
    // In the middle of the test's 1920 × 1080 screen.
    assert_eq!((frame.x, frame.y), (610., 340.));
    assert_ne!(frame.screen, away.screen);
}

#[gpui_kit::test]
async fn full_screen_windows_come_back_full_screen(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    let chart = app.pop_out(Chart, cx);
    let frames = |app: &TestApp, cx: &TestAppContext| {
        let chart = app
            .widget(Chart, cx)
            .read_with(cx, |w, _| w.window().cloned());
        [
            app.workspace.read_with(cx, |w, _| w.frame.clone()),
            chart.unwrap(),
        ]
    };
    let normal = frames(&app, cx);
    for window in [app.window, chart] {
        cx.update_window(window, |_, window, _| window.toggle_fullscreen())
            .unwrap();
        cx.simulate_window_resize(window, size(px(1920.), px(1080.)));
    }
    // The size to go back to is the one from before.
    let full = normal.map(|frame| Frame {
        state: WindowState::FullScreen,
        ..frame
    });
    assert_eq!(frames(&app, cx), full);
    app.quit(cx);

    let app = open_app(dir.path(), cx).await;
    let chart = app.popped(Chart, cx).expect("still popped out");
    for window in [app.window, chart] {
        let is_full = cx.update_window(window, |_, window, _| window.is_fullscreen());
        assert!(is_full.unwrap());
    }
    assert_eq!(frames(&app, cx), full);
}

#[gpui_kit::test]
async fn the_keyboard_enters_and_leaves_full_screen(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    let chart = app.pop_out(Chart, cx);
    let key = if cfg!(target_os = "macos") {
        "ctrl-cmd-f"
    } else {
        "f11"
    };
    let full = |window: AnyWindowHandle, cx: &mut TestAppContext| {
        cx.update_window(window, |_, window, _| window.is_fullscreen())
            .unwrap()
    };
    for (window, other) in [(app.window, chart), (chart, app.window)] {
        cx.update_window(window, |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();
        for expected in [true, false] {
            cx.update_window(window, |_, window, cx| {
                window.render_frame(cx);
                window.press(key, cx);
            })
            .unwrap();
            cx.run_until_parked();
            assert_eq!(full(window, cx), expected);
            assert!(!full(other, cx));
        }
    }
}

#[gpui_kit::test]
async fn reset_closes_popped_out_windows(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    app.pop_out(Chart, cx);
    app.pop_out(Orders, cx);
    assert_eq!(cx.windows().len(), 3);
    app.act(cx, |w, window, cx| w.reset(window, cx));
    assert_eq!(cx.windows(), [app.window]);
    assert_eq!(app.shape(cx), DEFAULT);
    assert_eq!(app.drawn(Chart, cx), 1);
}

#[gpui_kit::test]
async fn adding_an_open_orders_widget_raises_its_window(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    let orders = app.pop_out(Orders, cx);
    cx.update_window(app.window, |_, window, _| window.activate_window())
        .unwrap();
    cx.run_until_parked();
    app.add(Orders, cx);
    assert_eq!(cx.update(|cx| cx.active_window()), Some(orders));
    assert_eq!(cx.windows().len(), 2);
    assert_eq!(app.shape(cx), DEFAULT);
}

#[gpui_kit::test]
async fn everything_popped_out_leaves_a_working_workspace(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    for kind in WidgetKind::ALL {
        app.pop_out(kind, cx);
    }
    assert_eq!(cx.windows().len(), 6);
    app.add(Chart, cx);
    assert_eq!(app.drawn(Chart, cx), 1);
    for kind in WidgetKind::ALL {
        close(app.popped(kind, cx).unwrap(), cx);
    }
    app.draw(cx);
    assert_eq!(app.drawn(Chart, cx), 2);
    assert_eq!(app.kinds(cx).len(), 6);
}

fn key(symbol: &str) -> InstrumentKey {
    InstrumentKey::new(Exchange::Nse, symbol)
}

fn symbol(widget: &Entity<Widget>, cx: &TestAppContext) -> Option<InstrumentKey> {
    widget.read_with(cx, |w, _| w.symbol().cloned())
}

impl TestApp {
    fn charts(&self, cx: &TestAppContext) -> Vec<Entity<Widget>> {
        let mut widgets = self.workspace.read_with(cx, |w, cx| w.widgets(cx));
        widgets.retain(|w| w.read_with(cx, |w, _| w.kind() == Chart));
        widgets
    }

    /// The symbol in each chart, in the order of the layout.
    fn symbols(&self, cx: &TestAppContext) -> Vec<Option<InstrumentKey>> {
        self.charts(cx).iter().map(|w| symbol(w, cx)).collect()
    }

    /// Which chart is active, in the order of the layout.
    fn active(&self, cx: &mut TestAppContext) -> Option<usize> {
        let active = cx.update(|cx| charts::active(cx))?;
        self.charts(cx).iter().position(|chart| *chart == active)
    }

    /// Clicks in the middle of a chart in the main window.
    fn click_chart(&self, at: usize, cx: &mut TestAppContext) {
        cx.update_window(self.window, |_, window, cx| {
            let chart = window.find_all("chart")[at].bounds();
            click(window, chart.center(), cx);
        })
        .unwrap();
        self.draw(cx);
    }

    /// Opens the bar's sync menu and clicks an item.
    fn toggles(&self, item: &str, cx: &mut TestAppContext) {
        cx.update_window(self.window, |_, window, cx| window.click("chart-sync", cx))
            .unwrap();
        self.draw(cx);
        cx.update_window(self.window, |_, window, cx| {
            let item = window.find_by_label(item).bounds();
            click(window, item.center(), cx);
        })
        .unwrap();
        self.draw(cx);
    }

    /// Clicks a symbol in the watchlist, with an engine or without.
    fn choose(&self, symbol: &str, cx: &mut TestAppContext) {
        self.has_symbols(cx);
        cx.update_window(self.window, |_, window, cx| {
            let label = format!("NSE:{symbol}");
            let mut rows = (0..50usize).filter_map(|i| window.try_find(("row", i)));
            let row = rows.find(|row| row.label() == Some(&label));
            let at = row.expect("a row with the symbol").bounds().center();
            click(window, at, cx);
        })
        .unwrap();
        self.draw(cx);
    }
}

#[gpui_kit::test]
async fn a_symbol_goes_to_the_active_chart_only(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    app.choose("TCS", cx);
    // A new chart starts with that symbol and is the active one.
    app.add(Chart, cx);
    assert_eq!(app.symbols(cx), [Some(key("TCS")), Some(key("TCS"))]);
    assert_eq!(app.active(cx), Some(1));
    app.choose("INFY", cx);
    assert_eq!(app.symbols(cx), [Some(key("TCS")), Some(key("INFY"))]);

    app.click_chart(0, cx);
    assert_eq!(app.active(cx), Some(0));
    app.choose("SBIN", cx);
    assert_eq!(app.symbols(cx), [Some(key("SBIN")), Some(key("INFY"))]);
}

#[gpui_kit::test]
async fn a_click_anywhere_on_its_title_makes_a_chart_active(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    app.add(Chart, cx);
    // The text starts 17 points in.
    for (from_left, from_top) in [(6., 4.), (24., 14.), (64., 28.)] {
        for chart in [0, 1] {
            cx.update_window(app.window, |_, window, cx| {
                // The first tabs are the watchlist's, the charts' and the orders'.
                let title = window.find_all(0usize)[chart + 1].bounds().origin;
                let spot = title + gpui_kit::point(px(from_left), px(from_top));
                click(window, spot, cx);
            })
            .unwrap();
            app.draw(cx);
            assert_eq!(app.active(cx), Some(chart), "{from_left}, {from_top}");
        }
    }
}

#[gpui_kit::test]
async fn closing_another_chart_leaves_the_active_one(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    for _ in 0..2 {
        app.add(Chart, cx);
    }
    app.click_chart(1, cx);
    cx.update_window(app.window, |_, window, cx| {
        // After the watchlist's and the other charts'.
        let close = window.find_all_by_label("Close")[3].bounds();
        click(window, close.center(), cx);
    })
    .unwrap();
    app.draw(cx);
    assert_eq!(app.charts(cx).len(), 2);
    assert_eq!(app.active(cx), Some(1));
}

#[gpui_kit::test]
async fn popping_a_chart_out_makes_it_active(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    app.add(Chart, cx);
    cx.update_window(app.window, |_, window, cx| {
        let button = window.find_all_by_label("Pop out Chart")[0].bounds();
        click(window, button.center(), cx);
    })
    .unwrap();
    app.draw(cx);
    assert_eq!(app.active(cx), Some(0));
}

#[gpui_kit::test]
async fn a_chart_that_took_over_stays_active_when_moved(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    for _ in 0..2 {
        app.add(Chart, cx);
    }
    let [first, _, last] = app.charts(cx).try_into().unwrap();
    app.act(cx, |w, window, cx| {
        w.dock
            .update(cx, |dock, cx| dock.remove_panel(last, window, cx));
    });
    assert_eq!(app.active(cx), Some(0));
    // To the right edge, behind the other one.
    app.act(cx, |w, window, cx| {
        let id = PanelId::from(first.entity_id());
        w.dock.update(cx, |dock, cx| {
            let root = root(dock).unwrap();
            dock.split_at(root, id, Placement::Right, window, cx);
        });
    });
    assert_eq!(app.charts(cx)[1], first);
    assert_eq!(app.active(cx), Some(1));
}

#[gpui_kit::test]
async fn other_widgets_leave_the_active_chart_alone(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    app.add(Chart, cx);
    cx.update_window(app.window, |_, window, cx| {
        let orders = window.find("orders").bounds();
        click(window, orders.center(), cx);
    })
    .unwrap();
    app.add(Watchlist, cx);
    assert_eq!(app.active(cx), Some(1));
}

#[gpui_kit::test]
async fn a_popped_out_chart_can_be_the_active_one(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    let window = app.pop_out(Chart, cx);
    app.add(Chart, cx);
    // The chart in the main window has the focus there.
    app.click_chart(0, cx);
    assert_eq!(app.active(cx), Some(1));
    cx.update_window(window, |_, window, cx| {
        window.activate_window();
        window.render_frame(cx);
        let chart = window.find("chart").bounds();
        click(window, chart.center(), cx);
    })
    .unwrap();
    assert_eq!(app.active(cx), Some(0));

    // Going back to the main window for the watchlist changes nothing.
    cx.update_window(app.window, |_, window, _| window.activate_window())
        .unwrap();
    app.draw(cx);
    app.choose("SBIN", cx);
    assert_eq!(app.symbols(cx), [Some(key("SBIN")), None]);
    // Drawn there, not only known: no frame is asked for here.
    cx.update_window(window, |_, window, _| {
        assert_eq!(window.find("symbol").label(), Some("NSE:SBIN"));
    })
    .unwrap();
}

#[gpui_kit::test]
async fn closing_the_active_chart_makes_the_first_active(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    for _ in 0..2 {
        app.add(Chart, cx);
    }
    // Kept alive here, it is still closed.
    let last = app.charts(cx).pop().unwrap();
    app.act(cx, |w, window, cx| {
        let last = last.clone();
        w.dock
            .update(cx, |dock, cx| dock.remove_panel(last, window, cx));
    });
    assert_eq!(app.active(cx), Some(0));
    app.choose("TCS", cx);
    assert_eq!(app.symbols(cx), [Some(key("TCS")), None]);
    assert_eq!(symbol(&last, cx), None);
}

#[gpui_kit::test]
async fn without_a_chart_no_symbol_can_be_chosen(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    app.act(cx, |w, window, cx| w.close(Chart, window, cx));
    app.choose("TCS", cx);
    app.add(Chart, cx);
    assert_eq!(app.symbols(cx), [None]);
    app.choose("TCS", cx);
    assert_eq!(app.symbols(cx), [Some(key("TCS"))]);
}

#[gpui_kit::test]
async fn symbol_sync_shows_one_symbol_in_every_chart(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    app.choose("TCS", cx);
    app.add(Chart, cx);
    app.choose("INFY", cx);
    app.toggles("Symbol", cx);
    assert_eq!(app.symbols(cx), [Some(key("INFY")), Some(key("INFY"))]);
    app.choose("SBIN", cx);
    assert_eq!(app.symbols(cx), [Some(key("SBIN")), Some(key("SBIN"))]);

    app.toggles("Symbol", cx);
    app.choose("TCS", cx);
    assert_eq!(app.symbols(cx), [Some(key("SBIN")), Some(key("TCS"))]);
}

#[gpui_kit::test]
async fn symbol_sync_from_a_blank_chart_keeps_the_symbol_there_is(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    app.add(Chart, cx);
    app.choose("TCS", cx);
    app.click_chart(0, cx);
    assert_eq!(app.symbols(cx), [None, Some(key("TCS"))]);
    app.toggles("Symbol", cx);
    assert_eq!(app.symbols(cx), [Some(key("TCS")), Some(key("TCS"))]);
}

#[gpui_kit::test]
async fn charts_come_back_after_a_restart(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    for symbol in ["TCS", "SBIN", "INFY"] {
        if symbol != "TCS" {
            app.add(Chart, cx);
        }
        app.choose(symbol, cx);
    }
    app.click_chart(1, cx);
    // Saved by itself: a crash loses at most the last half second.
    cx.executor().advance_clock(Duration::from_millis(600));
    cx.run_until_parked();
    let saved = crate::layout::load(dir.path()).unwrap().unwrap();
    assert_eq!(saved, app.workspace.read_with(cx, |w, cx| w.layout(cx)));
    app.quit(cx);

    let app = open_app(dir.path(), cx).await;
    let symbols = ["TCS", "SBIN", "INFY"].map(|symbol| Some(key(symbol)));
    assert_eq!(app.symbols(cx), symbols);
    assert_eq!(app.active(cx), Some(1));
    app.toggles("Symbol", cx);
    app.quit(cx);

    let app = open_app(dir.path(), cx).await;
    assert!(cx.update(|cx| charts::sync(cx).symbol));
    assert_eq!(app.symbols(cx), [(); 3].map(|_| Some(key("SBIN"))));
}

/// What the bar says of the engine, and whether it offers to start it.
fn bar(app: &TestApp, cx: &mut TestAppContext) -> (String, bool) {
    app.draw(cx);
    cx.update_window(app.window, |_, window, _| {
        let said = window.find("engine-status").label().unwrap().to_string();
        (said, window.try_find("start-engine").is_some())
    })
    .unwrap()
}

#[gpui_kit::test]
async fn the_bar_shows_the_engine(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_app(dir.path(), cx).await;
    assert_eq!(bar(&app, cx), ("Engine starting".into(), false));
    for (status, said) in [
        (Status::Connected, "Engine connected"),
        (Status::Reconnecting, "Reconnecting"),
    ] {
        app.engine.tell(status);
        assert_eq!(bar(&app, cx), (said.into(), false));
    }
    let why = "the disk is full, and this reason is so long that it does not fit the bar ";
    let why = why.repeat(5);
    app.engine.tell(Status::NotRunning(why.clone()));
    assert_eq!(bar(&app, cx), (format!("Engine not running: {why}"), true));
    // However long the reason is, both buttons stay in the window.
    cx.update_window(app.window, |_, window, cx| {
        let right = window.bounds().size.width;
        assert!(window.find("add-widget").bounds().right() <= right);
        let start = window.find("start-engine").bounds();
        assert!(start.right() <= window.find("add-widget").bounds().left());
        click(window, start.center(), cx);
    })
    .unwrap();
    assert!(matches!(app.engine.commands.try_recv(), Ok(Command::Start)));
}

fn reply(status: u16, body: serde_json::Value) -> Answered {
    Ok(Reply { status, body })
}

/// The brokers as the engine lists them.
fn brokers() -> serde_json::Value {
    let row = |id: &str, name: &str, browser: bool, orders: bool| {
        json!({
            "broker": id,
            "name": name,
            "browser_login": browser,
            "capabilities": { "orders": orders, "sandbox": id == "dhan_sandbox" },
        })
    };
    json!({ "data": [
        row("paper", "Paper", false, true),
        row("dhan_sandbox", "Dhan sandbox", false, true),
        row("nuvama", "Nuvama", true, false),
    ] })
}

/// Paper mode, everyone logged in, nothing special.
fn calm() -> EngineState {
    EngineState {
        orders_to: "paper".into(),
        active: None,
        paper_mode: false,
        halted: false,
        halts: 0,
        sessions: ["paper", "dhan_sandbox", "nuvama"]
            .map(|id| (id.into(), Session::LoggedIn))
            .into(),
        symbols: 100,
        symbols_at: None,
        symbols_error: None,
        watchlists: 0,
    }
}

fn with_session(mut state: EngineState, broker: &str, session: Session) -> EngineState {
    let of = state.sessions.iter_mut().find(|(id, _)| id == broker);
    of.unwrap().1 = session;
    state
}

impl TestApp {
    /// Connects, and answers the app's question about the brokers.
    fn connect(&mut self, state: EngineState, cx: &mut TestAppContext) {
        self.engine.tell(Status::Connected);
        self.draw(cx);
        let ask = self.engine.asked().expect("a question about the brokers");
        assert_eq!(
            (ask.method.as_str(), &*ask.path),
            ("GET", "/api/v1/brokers")
        );
        ask.answer.send(reply(200, brokers())).unwrap();
        let revision = state.watchlists;
        self.say(state, cx);
        self.answers(watchlist::READ, watchlist::lists(revision, json!([])), cx);
    }

    fn say(&self, state: EngineState, cx: &mut TestAppContext) {
        self.engine.reports.send(Report::State(state)).unwrap();
        self.draw(cx);
    }

    /// Every event of the engine from now on.
    fn events(&self, cx: &mut TestAppContext) -> std::rc::Rc<std::cell::RefCell<Vec<EngineEvent>>> {
        let events = std::rc::Rc::<std::cell::RefCell<Vec<_>>>::default();
        let heard = events.clone();
        cx.update(|cx| {
            cx.subscribe(&engine::the(cx), move |_, event: &EngineEvent, _| {
                heard.borrow_mut().push(event.clone());
            })
            .detach();
        });
        events
    }
}

#[gpui_kit::test]
async fn the_engines_state_is_only_known_while_connected(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_app(dir.path(), cx).await;
    let state = |cx: &mut TestAppContext| cx.update(|cx| engine::the(cx).read(cx).state().cloned());
    assert_eq!(state(cx), None);
    app.connect(calm(), cx);
    assert_eq!(state(cx), Some(calm()));
    let names = cx.update(|cx| {
        let engine = engine::the(cx);
        let names = |row: &BrokerRow| row.name.clone();
        engine
            .read(cx)
            .brokers()
            .iter()
            .map(names)
            .collect::<Vec<_>>()
    });
    assert_eq!(names, ["Paper", "Dhan sandbox", "Nuvama"]);
    // The switch is told before the status that has it.
    app.engine
        .reports
        .send(Report::KillSwitch {
            halted: true,
            halts: 1,
        })
        .unwrap();
    app.draw(cx);
    assert!(state(cx).unwrap().halted);
    app.engine.tell(Status::Reconnecting);
    app.draw(cx);
    assert_eq!(state(cx), None);
}

#[gpui_kit::test]
async fn the_brokers_are_asked_for_again_if_that_failed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_app(dir.path(), cx).await;
    app.engine.tell(Status::Connected);
    app.draw(cx);
    let ask = app.engine.asked().unwrap();
    app.say(calm(), cx);
    app.answers(watchlist::READ, watchlist::lists(0, json!([])), cx);
    app.say(calm(), cx);
    assert!(app.engine.asked().is_none(), "one question at a time");
    ask.answer.send(Err(link::AskError::NoAnswer)).unwrap();
    app.draw(cx);
    // The engine may have nothing more to say for hours.
    cx.executor().advance_clock(Duration::from_secs(1));
    app.draw(cx);
    let ask = app.engine.asked().unwrap();
    ask.answer.send(reply(200, brokers())).unwrap();
    app.draw(cx);
    app.say(calm(), cx);
    assert!(app.engine.asked().is_none());
}

#[gpui_kit::test]
async fn a_kill_switch_lost_with_the_connection_is_an_event(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_app(dir.path(), cx).await;
    let events = app.events(cx);
    let on = EngineState {
        halted: true,
        ..calm()
    };
    app.connect(on.clone(), cx);
    // Turned off while connected: that is no surprise.
    app.say(calm(), cx);
    app.say(on.clone(), cx);
    app.engine.tell(Status::Reconnecting);
    app.connect(on, cx);
    assert_eq!(*events.borrow(), []);
    app.engine.tell(Status::Reconnecting);
    app.connect(calm(), cx);
    app.say(calm(), cx);
    assert_eq!(events.take(), [EngineEvent::KillSwitchLost]);
}

#[gpui_kit::test]
async fn a_session_that_ends_is_an_event(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_app(dir.path(), cx).await;
    let events = app.events(cx);
    let expired = with_session(calm(), "nuvama", Session::Expired);
    let ended = EngineEvent::SessionEnded {
        id: "nuvama".into(),
    };
    app.connect(expired.clone(), cx);
    assert_eq!(*events.borrow(), [], "it was so before the app started");
    app.say(calm(), cx);
    app.say(expired.clone(), cx);
    app.say(expired.clone(), cx);
    assert_eq!(events.take(), std::slice::from_ref(&ended));
    app.say(calm(), cx);
    app.engine.tell(Status::Reconnecting);
    app.connect(expired, cx);
    assert_eq!(events.take(), [ended]);
}

impl TestApp {
    /// The label of an element of the main window, if it is there.
    fn label(&self, id: &'static str, cx: &mut TestAppContext) -> Option<String> {
        self.draw(cx);
        cx.update_window(self.window, |_, window, _| {
            Some(window.try_find(id)?.label()?.to_owned())
        })
        .unwrap()
    }

    /// Clicks what has this label in the main window.
    fn click(&self, label: &str, cx: &mut TestAppContext) {
        self.draw(cx);
        cx.update_window(self.window, |_, window, cx| {
            let at = window.find_by_label(label).bounds();
            click(window, at.center(), cx);
        })
        .unwrap();
        self.draw(cx);
    }

    fn sees(&self, label: &str, cx: &mut TestAppContext) -> bool {
        self.draw(cx);
        cx.update_window(self.window, |_, window, _| {
            !window.find_all_by_label(label).is_empty()
        })
        .unwrap()
    }

    fn press(&self, key: &str, cx: &mut TestAppContext) {
        cx.update_window(self.window, |_, window, cx| window.press(key, cx))
            .unwrap();
        self.draw(cx);
    }

    /// What the notifications say, oldest first. Closes them.
    fn notes(&self, cx: &mut TestAppContext) -> Vec<String> {
        notes(self.window, cx)
    }

    /// The next request, which must be this one. Answers it.
    fn answers(
        &mut self,
        (method, path, body): (&str, &str, Option<serde_json::Value>),
        answer: Answered,
        cx: &mut TestAppContext,
    ) {
        self.draw(cx);
        let ask = self.engine.asked().expect("a request");
        assert_eq!(
            (ask.method.as_str(), &*ask.path, ask.body),
            (method, path, body)
        );
        ask.answer.send(answer).unwrap();
        self.draw(cx);
    }

    fn asks_nothing(&mut self, cx: &mut TestAppContext) {
        self.draw(cx);
        let ask = self.engine.asked().map(|ask| (ask.method, ask.path));
        assert_eq!(ask, None);
    }
}

fn notes(window: AnyWindowHandle, cx: &mut TestAppContext) -> Vec<String> {
    cx.run_until_parked();
    let said = cx
        .update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let notes = window.find_all("note");
            let said = notes.iter().map(|note| note.label().unwrap().to_owned());
            let said = said.collect();
            window.clear_notifications(cx);
            said
        })
        .unwrap();
    // They take a moment to leave, shorter than between two polls.
    cx.executor().advance_clock(Duration::from_millis(400));
    cx.run_until_parked();
    said
}

/// Dhan sandbox chosen, and orders go there.
fn at_dhan() -> EngineState {
    EngineState {
        orders_to: "dhan_sandbox".into(),
        active: Some("dhan_sandbox".into()),
        ..calm()
    }
}

fn settings(broker: serde_json::Value) -> (&'static str, &'static str, Option<serde_json::Value>) {
    ("PUT", "/api/v1/settings", Some(json!({ "broker": broker })))
}

#[gpui_kit::test]
async fn only_a_session_you_use_is_reported(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_app(dir.path(), cx).await;
    app.connect(calm(), cx);
    // At paper, Dhan's token is no business of yours.
    app.say(with_session(calm(), "dhan_sandbox", Session::Expired), cx);
    assert_eq!(app.notes(cx), [""; 0]);
    app.say(at_dhan(), cx);
    let nuvama = with_session(at_dhan(), "nuvama", Session::Expired);
    app.say(nuvama.clone(), cx);
    let said = "Nuvama has logged you out: log in again from the bar";
    assert_eq!(app.notes(cx), [said]);
    app.say(with_session(nuvama, "dhan_sandbox", Session::Expired), cx);
    let said = "Dhan sandbox's token has expired: orders to it are refused";
    assert_eq!(app.notes(cx), [said]);
    // An engine that starts with it expired sends orders to paper.
    app.say(at_dhan(), cx);
    app.engine.tell(Status::Reconnecting);
    let mut fallen = with_session(at_dhan(), "dhan_sandbox", Session::Expired);
    fallen.orders_to = "paper".into();
    app.connect(fallen, cx);
    let said = "Dhan sandbox's token has expired: orders go to paper trading";
    assert_eq!(app.notes(cx), [said]);
}

impl TestApp {
    fn resize(&self, width: f32, cx: &mut TestAppContext) {
        let size = size(px(width), px(320.));
        gpui_kit::VisualTestContext::from_window(self.window, cx).simulate_resize(size);
        self.draw(cx);
    }

    /// These are all in the window, and none covers another.
    fn all_fit(&self, ids: &[&'static str], cx: &mut TestAppContext) {
        self.draw(cx);
        cx.update_window(self.window, |_, window, _| {
            let right = window.viewport_size().width;
            let at: Vec<_> = ids
                .iter()
                .map(|&id| (id, window.find(id).bounds()))
                .collect();
            for (i, (id, one)) in at.iter().enumerate() {
                assert!(
                    one.left() >= px(0.) && one.right() <= right,
                    "{id}: {one:?}"
                );
                assert!(one.size.width > px(8.), "{id}: {one:?}");
                for (other, two) in &at[i + 1..] {
                    assert!(!one.intersects(two), "{id} {one:?} covers {other} {two:?}");
                }
            }
        })
        .unwrap();
    }
}

#[gpui_kit::test]
async fn a_narrow_window_hides_no_control(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_app(dir.path(), cx).await;
    let mut long = with_session(at_dhan(), "dhan_sandbox", Session::NotSetUp);
    long.orders_to = "paper".into();
    long.halted = true;
    app.connect(with_session(long, "nuvama", Session::Expired), cx);
    for width in [480., 700., 900., 1200., 1600.] {
        app.resize(width, cx);
        app.all_fit(
            &[
                "mode",
                "switch",
                "prices",
                "chart-sync",
                "kill-switch",
                "add-widget",
            ],
            cx,
        );
        assert_eq!(app.label("prices", cx).unwrap(), "No live prices");
    }
    for shown in [&["log-in"][..], &["open-login", "cancel-login"]] {
        for width in [480., 700., 900., 1200., 1600.] {
            app.resize(width, cx);
            app.all_fit(
                &[
                    &["mode", "switch", "chart-sync", "kill-switch", "add-widget"],
                    shown,
                ]
                .concat(),
                cx,
            );
        }
        if shown == ["log-in"] {
            app.logs_in(cx);
        }
    }
    app.engine
        .tell(Status::NotRunning("the disk is full ".repeat(9)));
    for width in [480., 700., 900., 1200., 1600.] {
        app.resize(width, cx);
        app.all_fit(
            &[
                "mode",
                "switch",
                "chart-sync",
                "kill-switch",
                "start-engine",
                "add-widget",
            ],
            cx,
        );
    }
}

#[gpui_kit::test]
async fn charts_need_their_symbols(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    let needed = |app: &TestApp| {
        let wanted = app.engine.wanted.borrow().clone();
        let mut needed: Vec<_> = wanted.iter().map(|(k, n)| (k.symbol.clone(), *n)).collect();
        needed.sort();
        needed
    };
    // Not by a watchlist, which needs its own symbols.
    let choose = |symbol: &str, cx: &mut TestAppContext| {
        cx.update(|cx| charts::choose(&key(symbol), cx));
        app.draw(cx);
    };
    assert_eq!(needed(&app), []);
    choose("INFY", cx);
    assert_eq!(needed(&app), [("INFY".into(), 1)]);
    app.add(Chart, cx);
    assert_eq!(needed(&app), [("INFY".into(), 2)]);

    let first = app.widget(Chart, cx);
    app.click_chart(0, cx);
    choose("TCS", cx);
    assert_eq!(needed(&app), [("INFY".into(), 1), ("TCS".into(), 1)]);
    // Popped out it still needs it; closed it doesn't.
    app.act(cx, |w, _, cx| w.pop_out(&first, cx));
    assert!(app.popped(Chart, cx).is_some());
    assert_eq!(needed(&app), [("INFY".into(), 1), ("TCS".into(), 1)]);
    app.act(cx, |w, window, cx| w.reset(window, cx));
    drop(first);
    app.draw(cx);
    assert_eq!(needed(&app), [("TCS".into(), 1)]);
}

#[gpui_kit::test]
async fn quitting_waits_for_the_engine(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    let mut commands = app.engine.commands;
    let saved = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let saving = saved.clone();
    let engine = std::thread::spawn(move || {
        let Some(Command::Stop(done)) = commands.blocking_recv() else {
            panic!("not told to stop");
        };
        std::thread::sleep(Duration::from_millis(100));
        saving.store(true, std::sync::atomic::Ordering::SeqCst);
        done.send(()).unwrap();
    });
    cx.update(|cx| cx.shutdown());
    assert!(saved.load(std::sync::atomic::Ordering::SeqCst));
    engine.join().unwrap();
}

#[gpui_kit::test]
async fn the_app_connects_to_a_stand_in_engine(cx: &mut TestAppContext) {
    // The link has a thread of its own, which wakes this one.
    cx.executor().allow_parking();
    let (tell_port, port) = std::sync::mpsc::channel();
    let (tell_heard, heard) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut engine = link::tests::stand_in(0, "prism-engine").await;
            tell_port.send(engine.port).unwrap();
            let message = engine.hears().await;
            tell_heard.send(link::tests::asked(&message)).unwrap();
            std::future::pending::<()>().await;
        });
    });
    let dir = tempfile::tempdir().unwrap();
    let config = link::Config {
        port: port.recv().unwrap(),
        key: std::sync::Arc::new(|| Ok("right".to_owned().into())),
        launch: std::sync::Arc::new(|| Err("one is running".into())),
        log: dir.path().join("engine.log"),
        times: Default::default(),
    };
    let nobody = link(cx);
    cx.update(|cx| engine::connect(config, cx)).unwrap();
    let app = open_linked(dir.path(), nobody, cx).await;
    cx.update(|cx| charts::choose(&key("INFY"), cx));
    let since = std::time::Instant::now();
    while bar(&app, cx).0 != "Engine connected" {
        assert!(
            since.elapsed() < Duration::from_secs(20),
            "{:?}",
            bar(&app, cx)
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let asked = heard.recv_timeout(Duration::from_secs(20)).unwrap();
    assert_eq!(asked, ("subscribe".into(), vec!["INFY".into()]));
}
