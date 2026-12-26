//! One widget: what the dock holds, for every kind.
//!
//! A widget doesn't know which window draws it, and keeps its content and
//! state wherever it is moved (docs/adr/0006).

use gpui_kit::component::IconName;
use gpui_kit::component::button::Button;
use gpui_kit::component::dock::{
    self, BasePanel, BasePanelView, PanelEvent, PanelInfo, PanelState, panel_handle, register_panel,
};
use gpui_kit::{
    AnyView, App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, Styled as _, Window, div,
};
use std::sync::Arc;

use crate::kind::{LinkColour, WidgetKind};
use crate::layout::{Frame, WidgetState};
use crate::placeholder;

pub struct Widget {
    kind: WidgetKind,
    state: WidgetState,
    /// The kind's own part, which outlives any move.
    pub(crate) content: AnyView,
    focus: FocusHandle,
}

/// What a widget asks of the workspace.
pub enum WidgetEvent {
    PopOut,
    /// Something that is saved changed.
    Changed,
}

impl Widget {
    pub fn new(kind: WidgetKind, state: WidgetState, cx: &mut App) -> Entity<Self> {
        cx.new(|cx| Self {
            kind,
            state,
            content: placeholder::content(kind, cx),
            focus: cx.focus_handle(),
        })
    }

    /// A widget added by hand: linked ones start blue.
    pub fn fresh(kind: WidgetKind, cx: &mut App) -> Entity<Self> {
        let state = WidgetState {
            link: kind.linked().then_some(LinkColour::Blue),
            ..Default::default()
        };
        Self::new(kind, state, cx)
    }

    pub fn kind(&self) -> WidgetKind {
        self.kind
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
    for kind in WidgetKind::ALL {
        register_panel(cx, kind.name(), move |saved, _, cx| {
            let state = match saved.info() {
                PanelInfo::Panel(state) => serde_json::from_value(state.clone()),
                _ => Ok(WidgetState::default()),
            };
            handle(Widget::new(kind, state.unwrap_or_default(), cx))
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

    fn dump(&self, _: &App) -> PanelState {
        let state = serde_json::to_value(&self.state).unwrap_or_default();
        PanelState {
            info: PanelInfo::panel(state),
            ..PanelState::new(self.kind.name())
        }
    }
}

impl dock::Panel for Widget {
    fn title(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        self.kind.title()
    }

    fn toolbar_buttons(&mut self, _: &mut Window, cx: &mut Context<Self>) -> Option<Vec<Button>> {
        let pop_out = Button::new("pop-out")
            .icon(IconName::ExternalLink)
            .accessibility_label(format!("Pop out {}", self.kind.title()))
            .tooltip("Pop out")
            .on_click(cx.listener(|_, _, _, cx| cx.emit(WidgetEvent::PopOut)));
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
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let body = div().id(self.kind.name());
        #[cfg(test)]
        let body = gpui_kit::TestSupportExt::test_support(body);
        body.track_focus(&self.focus)
            .size_full()
            .child(self.content.clone())
    }
}
