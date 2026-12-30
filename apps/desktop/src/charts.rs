//! Which chart a watchlist drives, for every window (docs/SPEC.md, Desktop
//! app): the active one, or all of them with symbol sync on.
//!
//! The model is OpenAlgo's: its trading page sends a chosen symbol to the
//! focused pane.

use gpui_kit::{App, BorrowAppContext as _, Entity, EntityId, Global, WeakEntity};
use prism_core::InstrumentKey;

use crate::widget::Widget;

#[derive(Default)]
pub struct Charts {
    /// The open charts, in the order of the layout.
    open: Vec<WeakEntity<Widget>>,
    /// The one last clicked. It may have closed since `open` was set.
    active: Option<EntityId>,
    sync_symbol: bool,
}

impl Global for Charts {}

/// Says which charts are open. When the active one is not, the first takes
/// over, and stays active wherever it is moved.
pub fn set_open(charts: &[Entity<Widget>], cx: &mut App) {
    let open = charts.iter().map(Entity::downgrade).collect();
    cx.update_global::<Charts, _>(|now, _| {
        now.open = open;
        if !charts.iter().any(|c| Some(c.entity_id()) == now.active) {
            now.active = charts.first().map(Entity::entity_id);
        }
    });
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
    let charts: Vec<_> = match sync_symbol(cx) {
        true => open(cx).collect(),
        false => active(cx).into_iter().collect(),
    };
    for chart in charts {
        chart.update(cx, |chart, cx| chart.set_symbol(symbol.clone(), cx));
    }
    // The watchlists mark it, in any window.
    cx.refresh_windows();
}

pub fn sync_symbol(cx: &App) -> bool {
    cx.global::<Charts>().sync_symbol
}

/// Turned on, every chart takes the active one's symbol. A blank one has none
/// to give, and takes the first there is.
pub fn set_sync_symbol(on: bool, cx: &mut App) {
    cx.update_global::<Charts, _>(|charts, _| charts.sync_symbol = on);
    let first = || open(cx).find_map(|chart| chart.read(cx).symbol().cloned());
    if on && let Some(symbol) = symbol(cx).or_else(first) {
        choose(&symbol, cx);
    }
}
