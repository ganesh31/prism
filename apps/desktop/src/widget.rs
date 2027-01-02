//! One widget: what the dock holds, for every kind.
//!
//! A widget doesn't know which window draws it, and keeps its content and
//! state wherever it is moved (docs/adr/0006).

use gpui_kit::base::v_flex;
use gpui_kit::component::button::Button;
use gpui_kit::component::dock::{
    self, BasePanel, BasePanelView, PanelControl, PanelEvent, PanelInfo, PanelState, panel_handle,
    register_panel,
};
use gpui_kit::component::{ActiveTheme as _, IconName};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyView, App, AppContext as _, Context, Entity, EntityId, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, Styled as _, Window, div, px,
};
use prism_core::InstrumentKey;
use std::sync::Arc;

use crate::chart::{Chart, IntervalChosen};
use crate::charts::{self, Charts};
use crate::engine::{self, Need};
use crate::kind::WidgetKind;
use crate::layout::{Frame, WidgetState};
use crate::placeholder;
use crate::watchlist::{ListChosen, Watchlist};

pub struct Widget {
    id: EntityId,
    kind: WidgetKind,
    state: WidgetState,
    /// The kind's own part, which outlives any move.
    pub(crate) content: AnyView,
    focus: FocusHandle,
    /// The symbol asked of the engine.
    need: Option<(InstrumentKey, Need)>,
}

/// What a widget asks of the workspace.
pub enum WidgetEvent {
    PopOut,
    /// Something that is saved changed.
    Changed,
}

impl Widget {
    pub fn new(kind: WidgetKind, state: WidgetState, cx: &mut App) -> Entity<Self> {
        cx.new(|cx| {
            let mut this = Self {
                id: cx.entity_id(),
                kind,
                content: Self::content(kind, &state, cx),
                focus: cx.focus_handle(),
                need: None,
                state,
            };
            if kind == WidgetKind::Chart {
                // After a restart.
                if this.state.active {
                    charts::set_active(this.id, cx);
                }
                this.ask_engine(cx);
            }
            this
        })
    }

    fn content(kind: WidgetKind, state: &WidgetState, cx: &mut Context<Self>) -> AnyView {
        match kind {
            WidgetKind::Watchlist => {}
            WidgetKind::Chart => {
                let chart = cx.new(|cx| Chart::new(state.symbol.clone(), &state.settings, cx));
                cx.subscribe(&chart, |this, chart, _: &IntervalChosen, cx| {
                    this.state.settings = chart.read(cx).settings();
                    cx.emit(WidgetEvent::Changed);
                })
                .detach();
                return chart.into();
            }
            _ => return placeholder::content(kind, cx),
        }
        let list = cx.new(|cx| Watchlist::new(&state.settings, cx));
        cx.subscribe(&list, |this, list, _: &ListChosen, cx| {
            this.state.settings = list.read(cx).settings();
            cx.emit(WidgetEvent::Changed);
        })
        .detach();
        list.into()
    }

    /// Keeps the engine sending what this chart shows. A watchlist asks for
    /// its own symbols.
    fn ask_engine(&mut self, cx: &App) {
        if self.need.as_ref().map(|(symbol, _)| symbol) != self.symbol() {
            let symbol = self.symbol().cloned();
            self.need = symbol.map(|symbol| (symbol.clone(), engine::need(symbol, cx)));
        }
    }

    /// A widget added by hand: a chart starts with the active one's symbol,
    /// and with interval sync on also its interval.
    pub fn fresh(kind: WidgetKind, cx: &mut App) -> Entity<Self> {
        let symbol = match kind {
            WidgetKind::Chart => charts::symbol(cx),
            _ => None,
        };
        let active = charts::active(cx).filter(|_| charts::sync(cx).interval);
        let settings = match kind {
            WidgetKind::Chart => active.map(|widget| widget.read(cx).state.settings.clone()),
            _ => None,
        };
        let state = WidgetState {
            symbol,
            settings: settings.unwrap_or_default(),
            ..Default::default()
        };
        Self::new(kind, state, cx)
    }

    pub fn kind(&self) -> WidgetKind {
        self.kind
    }

    /// The symbol a chart shows.
    pub fn symbol(&self) -> Option<&InstrumentKey> {
        let chart = self.kind == WidgetKind::Chart;
        self.state.symbol.as_ref().filter(|_| chart)
    }

    pub fn set_symbol(&mut self, symbol: InstrumentKey, cx: &mut Context<Self>) {
        self.state.symbol = Some(symbol.clone());
        self.ask_engine(cx);
        if let Some(chart) = self.chart() {
            chart.update(cx, |chart, cx| chart.set_symbol(symbol, cx));
        }
        cx.emit(WidgetEvent::Changed);
        cx.notify();
    }

    pub fn chart(&self) -> Option<Entity<Chart>> {
        self.content.clone().downcast().ok()
    }

    /// Makes this the chart that watchlists drive. Other widgets can't be.
    pub fn activate(&mut self, cx: &mut Context<Self>) {
        if self.kind == WidgetKind::Chart && !charts::is_active(self.id, cx) {
            charts::set_active(self.id, cx);
            cx.emit(WidgetEvent::Changed);
            // The frame moves, and the watchlists mark another symbol.
            cx.refresh_windows();
        }
    }

    /// Its own window's place, while it is popped out.
    pub fn window(&self) -> Option<&Frame> {
        self.state.window.as_ref()
    }

    pub fn set_window(&mut self, window: Option<Frame>, cx: &mut Context<Self>) {
        if self.state.window != window {
            self.state.window = window;
            cx.emit(WidgetEvent::Changed);
            cx.notify();
        }
    }
}

/// Teaches the dock to build each kind again from a saved layout.
pub fn register(cx: &mut App) {
    cx.set_global(Charts::default());
    for kind in WidgetKind::ALL {
        register_panel(cx, kind.name(), move |saved, _, cx| {
            let state = match saved.info() {
                PanelInfo::Panel(state) => WidgetState::read(state).0,
                _ => WidgetState::default(),
            };
            handle(Widget::new(kind, state, cx))
        });
    }
}

/// The widget as the dock takes it.
pub fn handle(widget: Entity<Widget>) -> Arc<dyn BasePanelView> {
    panel_handle(widget)
}

impl BasePanel for Widget {
    fn panel_name(&self) -> &'static str {
        self.kind.name()
    }

    /// A popped-out widget is drawn by its own window. The dock keeps its
    /// place meanwhile.
    fn visible(&self, _: &App) -> bool {
        self.state.window.is_none()
    }

    /// Zoomed, a widget would cover every other one, and popping it out would
    /// leave an empty window.
    fn zoomable(&self, _: &App) -> bool {
        false
    }

    fn dump(&self, cx: &App) -> PanelState {
        let state = WidgetState {
            symbol: self.symbol().cloned(),
            active: charts::is_active(self.id, cx),
            ..self.state.clone()
        };
        let state = serde_json::to_value(state).unwrap_or_default();
        PanelState {
            info: PanelInfo::panel(state),
            ..PanelState::new(self.kind.name())
        }
    }
}

impl dock::Panel for Widget {
    fn title(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // A click beside the text selects the tab too. This reaches past the
        // text; the tab cuts it off before its close button and a few points
        // from its left edge.
        let around = div()
            .absolute()
            .inset(px(-16.))
            .capture_any_mouse_down(cx.listener(|this, _, _, cx| this.activate(cx)));
        div().relative().child(self.kind.title()).child(around)
    }

    fn zoom_control(&self, _: &App) -> Option<PanelControl> {
        None
    }

    fn toolbar_buttons(&mut self, _: &mut Window, cx: &mut Context<Self>) -> Option<Vec<Button>> {
        let pop_out = Button::new("pop-out")
            .icon(IconName::ExternalLink)
            .accessibility_label(format!("Pop out {}", self.kind.title()))
            .tooltip("Pop out")
            .on_click(cx.listener(|this, _, _, cx| {
                this.activate(cx);
                cx.emit(WidgetEvent::PopOut);
            }));
        Some(vec![pop_out])
    }
}

impl EventEmitter<PanelEvent> for Widget {}
impl EventEmitter<WidgetEvent> for Widget {}

impl Focusable for Widget {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for Widget {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = v_flex().id(self.kind.name());
        #[cfg(test)]
        let body = gpui_kit::TestSupportExt::test_support(body);
        let chart = self.kind == WidgetKind::Chart;
        let framed = charts::several(cx) && charts::is_active(self.id, cx);
        body.track_focus(&self.focus)
            .size_full()
            // Not on focus: a click on a watchlist in another window gives
            // the chart last focused there its focus back first.
            .capture_any_mouse_down(cx.listener(|this, _, _, cx| this.activate(cx)))
            .when(chart, |body| {
                // Always there, so that nothing moves when it is seen.
                body.border_1().border_color(match framed {
                    true => cx.theme().blue,
                    false => cx.theme().transparent,
                })
            })
            .child(div().flex_1().min_h_0().child(self.content.clone()))
    }
}
