//! Which chart a watchlist drives, for every window (docs/SPEC.md, Desktop
//! app): the active one, or all of them with symbol sync on.
//!
//! The model is OpenAlgo's: its trading page sends a chosen symbol to the
//! focused pane.

use gpui_kit::{App, BorrowAppContext as _, Entity, EntityId, Global, WeakEntity};
use prism_core::InstrumentKey;
use serde::{Deserialize, Serialize};

use crate::chart::series::Interval;
use crate::chart::view::Stretch;
use crate::chart::{Chart, Pointed};
use crate::widget::Widget;

/// What is the same in every chart. Saved in the layout.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Sync {
    #[serde(rename = "sync_symbol")]
    pub symbol: bool,
    #[serde(rename = "sync_interval")]
    pub interval: bool,
    #[serde(rename = "sync_crosshair")]
    pub crosshair: bool,
    #[serde(rename = "sync_time")]
    pub time: bool,
}

impl Default for Sync {
    /// As in OpenAlgo.
    fn default() -> Self {
        Self {
            symbol: false,
            interval: false,
            crosshair: true,
            time: true,
        }
    }
}

#[derive(Default)]
pub struct Charts {
    /// The open charts, in the order of the layout.
    open: Vec<WeakEntity<Widget>>,
    /// The one last clicked. It may have closed since `open` was set.
    active: Option<EntityId>,
    sync: Sync,
}

impl Global for Charts {}

/// Says which charts are open. When the active one is not, the first takes
/// over, and stays active wherever it is moved.
pub fn set_open(charts: &[Entity<Widget>], cx: &mut App) {
    let before = several(cx);
    let open = charts.iter().map(Entity::downgrade).collect();
    cx.update_global::<Charts, _>(|now, _| {
        now.open = open;
        if !charts.iter().any(|c| Some(c.entity_id()) == now.active) {
            now.active = charts.first().map(Entity::entity_id);
        }
    });
    if several(cx) != before {
        // The charts show their sync menu, or hide it.
        cx.refresh_windows();
    }
}

fn open(cx: &App) -> impl Iterator<Item = Entity<Widget>> {
    cx.global::<Charts>()
        .open
        .iter()
        .filter_map(|w| w.upgrade())
}

/// The chart last clicked, or the first one when that is closed.
pub fn active(cx: &App) -> Option<Entity<Widget>> {
    let id = cx.global::<Charts>().active;
    open(cx)
        .find(|chart| Some(chart.entity_id()) == id)
        .or_else(|| open(cx).next())
}

pub fn is_active(id: EntityId, cx: &App) -> bool {
    active(cx).is_some_and(|chart| chart.entity_id() == id)
}

pub fn set_active(id: EntityId, cx: &mut App) {
    cx.update_global::<Charts, _>(|charts, _| charts.active = Some(id));
}

/// Whether there are charts to tell apart, or to sync.
pub fn several(cx: &App) -> bool {
    open(cx).nth(1).is_some()
}

/// The active chart's symbol.
pub fn symbol(cx: &App) -> Option<InstrumentKey> {
    active(cx)?.read(cx).symbol().cloned()
}

/// Shows a symbol in the active chart, or in every one with symbol sync on.
pub fn choose(symbol: &InstrumentKey, cx: &mut App) {
    let charts: Vec<_> = match sync(cx).symbol {
        true => open(cx).collect(),
        false => active(cx).into_iter().collect(),
    };
    for chart in charts {
        chart.update(cx, |chart, cx| chart.set_symbol(symbol.clone(), cx));
    }
    // The watchlists mark it, in any window.
    cx.refresh_windows();
}

pub fn sync(cx: &App) -> Sync {
    cx.global::<Charts>().sync
}

/// Turned on, every chart takes the active one's symbol or interval. A blank
/// one has neither to give, and takes the first there is.
pub fn set_sync(sync: Sync, cx: &mut App) {
    let before = cx.update_global::<Charts, _>(|now, _| std::mem::replace(&mut now.sync, sync));
    let first = || open(cx).find_map(|chart| chart.read(cx).symbol().cloned());
    if sync.symbol
        && !before.symbol
        && let Some(symbol) = symbol(cx).or_else(first)
    {
        choose(&symbol, cx);
    }
    if sync.interval
        && !before.interval
        && let Some(chart) = active(cx)
            .filter(|widget| widget.read(cx).symbol().is_some())
            .or_else(|| open(cx).find(|widget| widget.read(cx).symbol().is_some()))
            .or_else(|| active(cx))
            .and_then(|widget| widget.read(cx).chart())
    {
        interval_chosen(&chart, chart.read(cx).interval(), cx);
    }
    if before.time && !sync.time {
        for chart in contents(cx) {
            chart.update(cx, |chart, _| chart.stop_following());
        }
    }
    if before.crosshair && !sync.crosshair {
        for chart in contents(cx) {
            chart.update(cx, |chart, cx| chart.point(None, cx));
        }
    }
}

fn contents(cx: &App) -> Vec<Entity<Chart>> {
    open(cx).filter_map(|w| w.read(cx).chart()).collect()
}

fn others(from: &Entity<Chart>, cx: &App) -> Vec<Entity<Chart>> {
    let mut charts = contents(cx);
    charts.retain(|chart| chart != from);
    charts
}

// A chart tells these what was done in it. The others follow, and say nothing
// of it themselves.

pub fn interval_chosen(from: &Entity<Chart>, interval: Interval, cx: &mut App) {
    if sync(cx).interval {
        for chart in others(from, cx) {
            chart.update(cx, |chart, cx| chart.set_interval(interval, cx));
        }
    }
}

pub fn pointed(from: &Entity<Chart>, at: Option<Pointed>, cx: &mut App) {
    if sync(cx).crosshair {
        for chart in others(from, cx) {
            chart.update(cx, |chart, cx| chart.point(at.clone(), cx));
        }
    }
}

pub fn moved(from: &Entity<Chart>, stretch: Stretch, cx: &mut App) {
    if sync(cx).time {
        for chart in others(from, cx) {
            chart.update(cx, |chart, cx| {
                if !chart.moves_alone() {
                    chart.follow(stretch, cx);
                }
            });
        }
    }
}
