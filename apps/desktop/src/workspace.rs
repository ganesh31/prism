//! The main window: the bar, and the dock that holds every widget.

use std::path::PathBuf;
use std::time::Duration;

use gpui_kit::base::{Placement, h_flex};
use gpui_kit::component::button::Button;
use gpui_kit::component::dock::{
    BasePanelView as _, DockArea, DockEvent, DockLayout, DockPlacement, DockSkin, PaneRef,
    PanelHandle, PanelId, PanelStyle,
};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _, Theme};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Context, Entity, IntoElement,
    ParentElement as _, Pixels, Render, Result, Styled as _, Subscription, Task, TitlebarOptions,
    Window, WindowBounds, WindowOptions, div, point, px, size,
};

use crate::kind::WidgetKind;
use crate::layout::{self, Frame, Layout};
use crate::widget::{self, Widget};

#[cfg(test)]
mod tests;

/// How long the workspace must stay as it is before it is saved.
const SAVE_AFTER: Duration = Duration::from_millis(500);

pub struct Workspace {
    /// Where `layout.json` is kept.
    dir: PathBuf,
    dock: Entity<DockArea>,
    /// The main window's place.
    frame: Frame,
    /// A save waiting for the workspace to stay still.
    saving: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

/// Opens the main window with the saved layout, or the default one.
pub fn open(dir: PathBuf, cx: &mut App) -> Task<Result<(AnyWindowHandle, Entity<Workspace>)>> {
    let saved = layout::load(&dir);
    let place = saved
        .as_ref()
        .and_then(|layout| layout.window)
        .and_then(|frame| layout::fit(frame, &screens(cx)));
    let options = WindowOptions {
        window_bounds: place.map(|frame| WindowBounds::Windowed(frame.into())),
        window_min_size: Some(size(px(480.), px(320.))),
        titlebar: Some(TitlebarOptions {
            title: Some("Prism".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    gpui_kit::open_window(options, cx, |window, cx| {
        cx.new(|cx| Workspace::new(dir, saved, window, cx))
    })
}

impl Workspace {
    fn new(
        dir: PathBuf,
        saved: Option<Layout>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Theme::sync_system_appearance(Some(window), cx);
        let (dock, skin) = DockSkin::dock_area("workspace", None, window, cx);
        // A tab for every widget, a lone one too, so each has its close button.
        skin.set_panel_style(PanelStyle::TabBar, cx);
        skin.set_close_button_visible(true, cx);

        let subscriptions = vec![
            cx.subscribe(&dock, |this, _, event, cx| {
                if matches!(event, DockEvent::LayoutChanged) {
                    this.save_soon(cx);
                }
            }),
            cx.observe_window_bounds(window, |this, window, cx| {
                this.frame = window.bounds().into();
                this.save_soon(cx);
            }),
            cx.observe_window_appearance(window, |_, window, cx| {
                Theme::sync_system_appearance(Some(window), cx);
            }),
            cx.on_app_quit(|this, cx| {
                this.save(cx);
                async {}
            }),
        ];
        let this = cx.weak_entity();
        window.on_window_should_close(cx, move |_, cx| {
            this.update(cx, |this, cx| this.save(cx)).ok();
            // Without its main window the app has nothing to come back to,
            // and the other windows go with it.
            cx.quit();
            true
        });

        let mut this = Self {
            dir,
            dock,
            frame: window.bounds().into(),
            saving: None,
            _subscriptions: subscriptions,
        };
        this.dock.update(cx, |dock, cx| {
            dock.set_center_emptiable(true, window, cx);
        });
        let loaded = saved.is_some_and(|layout| {
            this.dock
                .update(cx, |dock, cx| dock.load(layout.dock, window, cx))
                .is_ok()
        });
        if !loaded {
            this.reset(window, cx);
        }
        this
    }

    /// Every widget, in the order of the layout.
    pub fn widgets(&self, cx: &App) -> Vec<Entity<Widget>> {
        let dock = self.dock.read(cx);
        let Some(tree) = dock.layout(DockPlacement::Center) else {
            return Vec::new();
        };
        tree.panels()
            .filter_map(|id| dock.panel(id))
            .filter_map(|panel| PanelHandle::of(panel)?.view().downcast().ok())
            .collect()
    }

    fn find(&self, kind: WidgetKind, cx: &App) -> Option<Entity<Widget>> {
        self.widgets(cx)
            .into_iter()
            .find(|widget| widget.read(cx).kind() == kind)
    }

    /// Opens a widget at the right edge. One that may only be open once, and
    /// is, comes to the front instead.
    pub fn add(&mut self, kind: WidgetKind, window: &mut Window, cx: &mut Context<Self>) {
        if !kind.many()
            && let Some(open) = self.find(kind, cx)
        {
            return self.show(&open, window, cx);
        }
        let widget = Widget::fresh(kind, cx);
        self.dock.update(cx, |dock, cx| {
            let front = first_front(dock);
            let id = PanelId::from(widget.entity_id());
            dock.add_panel_view(
                widget::handle(widget),
                DockPlacement::Center,
                None,
                window,
                cx,
            );
            // The dock adds to its first tabs. From there the widget moves to
            // the edge, and the tab it covered comes back to the front.
            if let Some(front) = front {
                if let Some(tree) = dock.layout(DockPlacement::Center) {
                    let root = tree.root().id();
                    dock.split_at(root, id, Placement::Right, window, cx);
                }
                dock.select_panel(front, window, cx);
            }
        });
    }

    fn show(&mut self, widget: &Entity<Widget>, window: &mut Window, cx: &mut Context<Self>) {
        let id = PanelId::from(widget.entity_id());
        self.dock
            .update(cx, |dock, cx| dock.select_panel(id, window, cx));
    }

    /// Puts the default layout back.
    pub fn reset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut tabs = |kinds: &[WidgetKind]| {
            kinds.iter().fold(DockLayout::tabs(), |tabs, &kind| {
                let widget = Widget::fresh(kind, cx);
                tabs.panel_view(widget::handle(widget), cx)
            })
        };
        let layout = DockLayout::h_split()
            .child(tabs(&[WidgetKind::Watchlist]), Some(px(260.)))
            .child(
                DockLayout::v_split()
                    .child(tabs(&[WidgetKind::Chart]), None)
                    .child(
                        tabs(&[
                            WidgetKind::Orders,
                            WidgetKind::Positions,
                            WidgetKind::Trades,
                        ]),
                        Some(px(220.)),
                    ),
                None,
            );
        self.dock
            .update(cx, |dock, cx| dock.set_center(layout, window, cx));
    }

    fn layout(&self, cx: &App) -> Layout {
        Layout {
            version: layout::VERSION,
            window: Some(self.frame),
            dock: self.dock.read(cx).dump(cx),
        }
    }

    fn save(&mut self, cx: &App) {
        self.saving = None;
        if let Err(e) = layout::save(&self.dir, &self.layout(cx)) {
            eprintln!("cannot save the layout: {e}");
        }
    }

    fn save_soon(&mut self, cx: &mut Context<Self>) {
        self.saving = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SAVE_AFTER).await;
            this.update(cx, |this, cx| this.save(cx)).ok();
        }));
    }

    #[cfg(test)]
    fn close(&mut self, kind: WidgetKind, window: &mut Window, cx: &mut Context<Self>) {
        let widget = self.find(kind, cx).expect("an open widget");
        self.dock
            .update(cx, |dock, cx| dock.remove_panel(widget, window, cx));
    }

    fn bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.weak_entity();
        h_flex()
            .px_3()
            .py_1()
            .justify_between()
            .border_b_1()
            .border_color(cx.theme().border)
            .child("Prism")
            .child(
                Button::new("add-widget")
                    .icon(IconName::Plus)
                    .label("Add widget")
                    .small()
                    .dropdown_menu(move |menu, _, _| {
                        let menu = WidgetKind::ALL.into_iter().fold(menu, |menu, kind| {
                            let this = this.clone();
                            menu.item(PopupMenuItem::new(kind.title()).on_click(
                                move |_, window, cx| {
                                    this.update(cx, |this, cx| this.add(kind, window, cx)).ok();
                                },
                            ))
                        });
                        let this = this.clone();
                        menu.separator()
                            .item(PopupMenuItem::new("Reset layout").on_click(
                                move |_, window, cx| {
                                    this.update(cx, |this, cx| this.reset(window, cx)).ok();
                                },
                            ))
                    }),
            )
    }
}

impl Render for Workspace {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(self.bar(cx))
            .child(div().flex_1().min_h_0().child(self.dock.clone()))
    }
}

/// The widget in front in the dock's first tabs, which a new one would cover.
fn first_front(dock: &DockArea) -> Option<PanelId> {
    let mut front = None;
    dock.layout(DockPlacement::Center)?
        .root()
        .walk(&mut |node| {
            if front.is_none()
                && let PaneRef::Tabs { panels, active_ix } = node.kind()
            {
                front = panels.get(active_ix).copied();
            }
        });
    front
}

fn screens(cx: &App) -> Vec<Frame> {
    cx.displays()
        .iter()
        .map(|screen| screen.bounds().into())
        .collect()
}

impl From<Bounds<Pixels>> for Frame {
    fn from(b: Bounds<Pixels>) -> Self {
        Self {
            x: b.origin.x.as_f32(),
            y: b.origin.y.as_f32(),
            width: b.size.width.as_f32(),
            height: b.size.height.as_f32(),
        }
    }
}

impl From<Frame> for Bounds<Pixels> {
    fn from(f: Frame) -> Self {
        Bounds::new(point(px(f.x), px(f.y)), size(px(f.width), px(f.height)))
    }
}
