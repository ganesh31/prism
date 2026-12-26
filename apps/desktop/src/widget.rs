//! One widget: what the dock holds, for every kind.
//!
//! A widget doesn't know which window draws it, and keeps its content and
//! state wherever it is moved (docs/adr/0006).

use gpui_kit::base::{h_flex, v_flex};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dock::{
    self, BasePanel, BasePanelView, PanelControl, PanelEvent, PanelInfo, PanelState, panel_handle,
    register_panel,
};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyView, App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, ParentElement as _, Render,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, rgb,
};
use prism_core::InstrumentKey;
use std::sync::Arc;

use crate::engine::{self, Need};
use crate::kind::{LinkColour, WidgetKind};
use crate::layout::{Frame, WidgetState};
use crate::links::{self, Links};
use crate::placeholder;

pub struct Widget {
    kind: WidgetKind,
    state: WidgetState,
    /// The kind's own part, which outlives any move.
    pub(crate) content: AnyView,
    focus: FocusHandle,
    /// The symbol asked of the engine.
    need: Option<(InstrumentKey, Need)>,
    _links: Subscription,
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
                kind,
                content: placeholder::content(kind, cx.weak_entity(), cx),
                focus: cx.focus_handle(),
                need: None,
                _links: cx.observe_global::<Links>(|this: &mut Self, cx| {
                    this.ask_engine(cx);
                    cx.notify();
                }),
                state,
            };
            // The first of a colour brings its symbol, also after a restart.
            this.offer_symbol(cx);
            this.ask_engine(cx);
            this
        })
    }

    fn offer_symbol(&self, cx: &mut Context<Self>) {
        if let (Some(colour), Some(symbol)) = (self.state.link, &self.state.symbol)
            && cx.global::<Links>().symbol(colour).is_none()
        {
            links::choose(colour, symbol.clone(), cx);
        }
    }

    /// Keeps the engine sending what this widget shows. A watchlist needs its
    /// whole list, which comes with P-24.
    fn ask_engine(&mut self, cx: &App) {
        let symbol = self.symbol(cx).filter(|_| self.kind == WidgetKind::Chart);
        if self.need.as_ref().map(|(symbol, _)| symbol) != symbol.as_ref() {
            self.need = symbol.map(|symbol| (symbol.clone(), engine::need(symbol, cx)));
        }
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

    pub fn link(&self) -> Option<LinkColour> {
        self.state.link
    }

    /// Joining a colour takes its symbol; leaving one keeps it.
    pub fn set_link(&mut self, link: Option<LinkColour>, cx: &mut Context<Self>) {
        self.state.symbol = self.symbol(cx);
        self.state.link = link;
        self.offer_symbol(cx);
        self.ask_engine(cx);
        cx.emit(WidgetEvent::Changed);
        cx.notify();
    }

    /// The symbol it shows: its colour's, or its own without one.
    pub fn symbol(&self, cx: &App) -> Option<InstrumentKey> {
        match self.state.link {
            Some(colour) => cx.global::<Links>().symbol(colour).cloned(),
            None => self.state.symbol.clone(),
        }
    }

    /// Shows this symbol, in every widget of its colour.
    pub fn choose(&mut self, symbol: InstrumentKey, cx: &mut Context<Self>) {
        match self.state.link {
            Some(colour) => links::choose(colour, symbol, cx),
            None => self.state.symbol = Some(symbol),
        }
        self.ask_engine(cx);
        cx.emit(WidgetEvent::Changed);
        cx.notify();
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
    cx.set_global(Links::default());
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

    /// Zoomed, a widget would cover every other one, and popping it out would
    /// leave an empty window.
    fn zoomable(&self, _: &App) -> bool {
        false
    }

    fn dump(&self, cx: &App) -> PanelState {
        let state = WidgetState {
            symbol: self.symbol(cx),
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
    fn title(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        self.kind.title()
    }

    fn zoom_control(&self, _: &App) -> Option<PanelControl> {
        None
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
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = v_flex().id(self.kind.name());
        #[cfg(test)]
        let body = gpui_kit::TestSupportExt::test_support(body);
        body.track_focus(&self.focus)
            .size_full()
            .when(self.kind.linked(), |body| body.child(self.header(cx)))
            .child(div().flex_1().min_h_0().child(self.content.clone()))
    }
}

impl Widget {
    /// The colour and the symbol. It is part of the widget and not of the
    /// dock's title, so a popped-out window has it too.
    fn header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let link = self.link();
        let this = cx.weak_entity();
        let title = |link: Option<LinkColour>| link.map_or("No colour", LinkColour::title);
        let label = format!("Link colour: {}", title(link));
        let colours = Button::new("link-colour")
            .child(dot(link, cx))
            .accessibility_label(label.clone())
            .tooltip(label)
            .xsmall()
            .ghost()
            .dropdown_menu(move |menu, _, _| {
                let choices = LinkColour::ALL.into_iter().map(Some).chain([None]);
                choices.fold(menu, |menu, choice| {
                    let this = this.clone();
                    menu.item(
                        PopupMenuItem::element(move |_, cx| {
                            h_flex().gap_2().child(dot(choice, cx)).child(title(choice))
                        })
                        .accessibility_label(title(choice))
                        .checked(choice == link)
                        .on_click(move |_, _, cx| {
                            this.update(cx, |this, cx| this.set_link(choice, cx)).ok();
                        }),
                    )
                })
            });
        let symbol = self.symbol(cx).map(|symbol| symbol.to_string());
        let shown = div().id("symbol").children(symbol.clone());
        #[cfg(test)]
        let shown = gpui_kit::TestSupportExt::test_support(shown);
        h_flex()
            .px_2()
            .py_1()
            .gap_2()
            .child(colours)
            .child(shown.when_some(symbol, |shown, symbol| shown.aria_label(symbol)))
    }
}

/// A colour as a dot; a ring without one.
fn dot(link: Option<LinkColour>, cx: &App) -> impl IntoElement {
    let dot = div().size_3().rounded_full().border_1();
    match link {
        Some(colour) => dot.bg(rgb(colour.rgb())).border_color(rgb(colour.rgb())),
        None => dot.border_color(cx.theme().muted_foreground),
    }
}
