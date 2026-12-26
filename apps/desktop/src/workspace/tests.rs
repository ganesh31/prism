//! The workspace, driven in windows without a screen.

use std::path::Path;
use std::time::Duration;

use gpui_kit::component::dock::{PanelInfo, PanelState};
use gpui_kit::test::{TestQueryExt, TestWindowExt};
use gpui_kit::{AnyWindowHandle, Entity, TestAppContext, Window};
use serde_json::json;

use super::*;
use crate::kind::WidgetKind::*;

const DEFAULT: &str = "h[(watchlist*) v[(chart*) (orders* positions trades)]]";

/// An open app: its main window and the workspace in it.
struct TestApp {
    window: AnyWindowHandle,
    workspace: Entity<Workspace>,
}

async fn open_app(dir: &Path, cx: &mut TestAppContext) -> TestApp {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::widget::register(cx);
    });
    let task = cx.update(|cx| open(dir.to_path_buf(), cx));
    let (window, workspace) = task.await.unwrap();
    let app = TestApp { window, workspace };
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

    /// Closes the app as its close button does.
    fn quit(self, cx: &mut TestAppContext) {
        let mut window = gpui_kit::VisualTestContext::from_window(self.window, cx);
        assert!(window.simulate_close());
        cx.update_window(self.window, |_, window, _| window.remove_window())
            .unwrap();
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
    let before = app.workspace.read_with(cx, |w, cx| w.layout(cx));
    app.quit(cx);

    let app = open_app(dir.path(), cx).await;
    let after = app.workspace.read_with(cx, |w, cx| w.layout(cx));
    assert_eq!(after, before);
    assert_eq!(app.kinds(cx).len(), 6);
}

#[gpui_kit::test]
async fn a_change_is_saved_without_closing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let app = open_app(dir.path(), cx).await;
    app.add(Chart, cx);
    cx.executor().advance_clock(Duration::from_millis(600));
    cx.run_until_parked();
    let saved = crate::layout::load(dir.path()).expect("a saved layout");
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
    let saved = crate::layout::load(dir.path()).unwrap();
    let depth = &saved.dock.center.children[0].children[0];
    assert_eq!(depth.panel_name, "depth");
    assert_eq!(depth.info, PanelInfo::panel(json!({"levels": 20})));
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
