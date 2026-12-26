//! The main window: the bar, and the dock that holds every widget.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use gpui_kit::base::{Placement, h_flex};
use gpui_kit::component::button::Button;
use gpui_kit::component::dock::{
    BasePanelView as _, DockArea, DockEvent, DockLayout, DockPlacement, DockSkin, NodeId, PaneRef,
    PanelHandle, PanelId, PanelInfo, PanelStyle,
};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _, Theme};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Context, Entity, EntityId, InteractiveElement as _,
    IntoElement, ParentElement as _, Pixels, Render, Result, StatefulInteractiveElement as _,
    Styled as _, Subscription, Task, Window, WindowOptions, div, px, size,
};

use crate::engine;
use crate::kind::WidgetKind;
use crate::layout::{self, Frame, Layout, WindowState};
use crate::link::Status;
use crate::widget::{self, Widget, WidgetEvent};
use crate::{place, popout};

#[cfg(test)]
mod tests;

/// How long the workspace must stay as it is before it is saved.
const SAVE_AFTER: Duration = Duration::from_millis(500);

pub struct Workspace {
    /// Where `layout.json` is kept. `None` when the file there can't be read
    /// and can't be kept aside either: it is not written over.
    dir: Option<PathBuf>,
    dock: Entity<DockArea>,
    /// The main window's place.
    frame: Frame,
    /// The windows of the widgets that are popped out, by widget; `None`
    /// while one is opening.
    popouts: HashMap<EntityId, Option<AnyWindowHandle>>,
    /// The widgets in the dock that this listens to.
    followed: HashMap<EntityId, Subscription>,
    /// A save waiting for the workspace to stay still.
    saving: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

/// Opens the main window with the saved layout, or the default one.
pub fn open(dir: PathBuf, cx: &mut App) -> Task<Result<(AnyWindowHandle, Entity<Workspace>)>> {
    let (dir, saved) = match layout::load(&dir) {
        Ok(saved) => (Some(dir), saved),
        Err(e) => {
            eprintln!("cannot keep a copy of the old layout, so changes are not saved: {e}");
            (None, None)
        }
    };
    let options = WindowOptions {
        window_min_size: Some(size(px(480.), px(320.))),
        ..match saved.as_ref().and_then(|layout| layout.window.as_ref()) {
            Some(frame) => place::options("Prism", frame, cx),
            None => place::titled("Prism"),
        }
    };
    gpui_kit::open_window(options, cx, |window, cx| {
        cx.new(|cx| Workspace::new(dir, saved, window, cx))
    })
}

impl Workspace {
    fn new(
        dir: Option<PathBuf>,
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
            cx.observe(&engine::the(cx), |_, _, cx| cx.notify()),
            cx.subscribe(&dock, |this, _, event, cx| {
                if matches!(event, DockEvent::LayoutChanged) {
                    this.follow(cx);
                    this.save_soon(cx);
                }
            }),
            cx.observe_window_bounds(window, |this, window, cx| {
                this.frame = place::of(window, Some(&this.frame), cx);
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

        let before = saved.as_ref().and_then(|layout| layout.window.as_ref());
        let mut this = Self {
            dir,
            dock,
            frame: place::of(window, before, cx),
            popouts: HashMap::new(),
            followed: HashMap::new(),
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
            let columns = columns(dock, cx);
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
            let Some(front) = front else { return };
            if let Some(root) = root(dock) {
                dock.split_at(root, id, Placement::Right, window, cx);
            }
            dock.select_panel(front, window, cx);
            // The new column gets as much as the others have on average; they
            // make room for it in proportion.
            if let Some(root) = root(dock) {
                let all: Pixels = columns.iter().copied().sum();
                let count = columns.len() as f32;
                let mut sizes: Vec<_> = columns
                    .iter()
                    .map(|&column| column * (count / (count + 1.)))
                    .collect();
                sizes.push(all / (count + 1.));
                dock.set_split_sizes(root, sizes, window, cx);
            }
        });
    }

    fn show(&mut self, widget: &Entity<Widget>, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(Some(popout)) = self.popouts.get(&widget.entity_id()) {
            popout
                .update(cx, |_, window, _| window.activate_window())
                .ok();
            return;
        }
        let id = PanelId::from(widget.entity_id());
        self.dock
            .update(cx, |dock, cx| dock.select_panel(id, window, cx));
    }

    /// Moves a widget into its own window. It keeps its place in the dock,
    /// hidden, so it can return there.
    pub fn pop_out(&mut self, widget: &Entity<Widget>, cx: &mut Context<Self>) {
        // Each new one a little lower, so none hides another.
        let step = 30. * (self.popouts.len() + 2) as f32;
        let frame = Frame {
            screen: self.frame.screen.clone(),
            x: self.frame.x + step,
            y: self.frame.y + step,
            width: 720.,
            height: 480.,
            state: WindowState::Normal,
        };
        widget.update(cx, |widget, cx| widget.set_window(Some(frame), cx));
        self.follow(cx);
    }

    /// Shows a popped-out widget in the dock again. Its window is closing.
    pub fn put_back(&mut self, widget: &Entity<Widget>, cx: &mut Context<Self>) {
        self.popouts.remove(&widget.entity_id());
        widget.update(cx, |widget, cx| widget.set_window(None, cx));
        self.follow(cx);
    }

    /// Brings the windows and subscriptions in line with the widgets: one
    /// that is popped out has a window, one that is gone has neither.
    fn follow(&mut self, cx: &mut Context<Self>) {
        let widgets: HashMap<_, _> = self
            .widgets(cx)
            .into_iter()
            .map(|widget| (widget.entity_id(), widget))
            .collect();
        self.followed.retain(|id, _| widgets.contains_key(id));
        for (&id, widget) in &widgets {
            self.followed.entry(id).or_insert_with(|| {
                cx.subscribe(widget, |this, widget, event, cx| match event {
                    WidgetEvent::PopOut => this.pop_out(&widget, cx),
                    WidgetEvent::Changed => this.save_soon(cx),
                })
            });
            if let Some(frame) = widget.read(cx).window().cloned()
                && !self.popouts.contains_key(&id)
            {
                self.popouts.insert(id, None);
                self.open_popout(widget.clone(), frame, cx);
            }
        }
        self.popouts.retain(|id, window| {
            let open = widgets
                .get(id)
                .is_some_and(|widget| widget.read(cx).window().is_some());
            if !open && let Some(window) = window {
                window
                    .update(cx, |_, window, _| window.remove_window())
                    .ok();
            }
            open
        });
        // The dock draws a widget again only when it is told to look.
        cx.refresh_windows();
    }

    fn open_popout(&mut self, widget: Entity<Widget>, frame: Frame, cx: &mut Context<Self>) {
        let opening = popout::open(cx.entity(), widget.clone(), &frame, cx);
        cx.spawn(async move |this, cx| {
            let opened = opening.await;
            this.update(cx, |this, cx| match opened {
                Ok(window) => match this.popouts.get_mut(&widget.entity_id()) {
                    Some(slot) => *slot = Some(window),
                    // Put back or closed while its window was opening.
                    None => {
                        window
                            .update(cx, |_, window, _| window.remove_window())
                            .ok();
                    }
                },
                Err(e) => {
                    eprintln!("cannot open a window: {e}");
                    this.put_back(&widget, cx);
                }
            })
            .ok();
        })
        .detach();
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
            window: Some(self.frame.clone()),
            dock: self.dock.read(cx).dump(cx),
        }
    }

    fn save(&mut self, cx: &App) {
        self.saving = None;
        if let Some(dir) = &self.dir
            && let Err(e) = layout::save(dir, &self.layout(cx))
        {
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

    /// How the engine stands, and a button to start one that is not running.
    fn engine(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let engine = engine::the(cx);
        let status = engine.read(cx).status().clone();
        let theme = cx.theme();
        let (colour, said) = match &status {
            Status::Starting => (theme.warning, "Engine starting".to_owned()),
            Status::Connected => (theme.success, "Engine connected".into()),
            Status::Reconnecting => (theme.warning, "Reconnecting".into()),
            Status::NotRunning(why) => (theme.danger, format!("Engine not running: {why}")),
        };
        let shown = div().id("engine-status").min_w_0().truncate();
        #[cfg(test)]
        let shown = gpui_kit::TestSupportExt::test_support(shown);
        let whole = said.clone();
        h_flex()
            .flex_1()
            .min_w_0()
            .gap_2()
            .child(div().flex_none().size_2().rounded_full().bg(colour))
            .child(
                shown
                    .text_sm()
                    .aria_label(said.clone())
                    .child(said)
                    .tooltip(move |window, cx| Tooltip::new(whole.clone()).build(window, cx)),
            )
            .when(matches!(status, Status::NotRunning(_)), |bar| {
                bar.child(
                    Button::new("start-engine")
                        .label("Start")
                        .accessibility_label("Start the engine")
                        .xsmall()
                        .flex_none()
                        .on_click(move |_, _, cx| engine.read(cx).start()),
                )
            })
    }

    fn bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.weak_entity();
        h_flex()
            .px_3()
            .py_1()
            .justify_between()
            .border_b_1()
            .border_color(cx.theme().border)
            .gap_4()
            .child("Prism")
            .child(self.engine(cx))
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

fn root(dock: &DockArea) -> Option<NodeId> {
    Some(dock.layout(DockPlacement::Center)?.root().id())
}

/// How wide each column of the dock is. One, when it is split in rows.
fn columns(dock: &DockArea, cx: &App) -> Vec<Pixels> {
    match dock.dump(cx).center.info {
        PanelInfo::Stack { sizes, axis: 0 } => sizes,
        _ => vec![dock.bounds().size.width],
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
