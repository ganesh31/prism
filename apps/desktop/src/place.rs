//! Where windows are, and putting them back there.

use gpui_kit::{
    App, Bounds, PlatformDisplay, TitlebarOptions, Window, WindowBounds, WindowOptions, point, px,
    size,
};

use crate::layout::{self, Frame, WindowState};

/// Where a window is now. `before` is where it was last seen: maximised or in
/// full screen it keeps that frame, because not every system tells which one
/// it goes back to.
pub fn of(window: &Window, before: Option<&Frame>, cx: &App) -> Frame {
    // Unlike `bounds`, on Windows these stay the same while it is minimised.
    let now = window.window_bounds();
    let state = match now {
        _ if window.is_fullscreen() => WindowState::FullScreen,
        WindowBounds::Fullscreen(_) => WindowState::FullScreen,
        WindowBounds::Maximized(_) => WindowState::Maximized,
        WindowBounds::Windowed(_) => WindowState::Normal,
    };
    if state != WindowState::Normal
        && let Some(before) = before
    {
        return Frame {
            state,
            ..before.clone()
        };
    }
    let bounds = now.get_bounds();
    // Its contents only: on macOS the bounds count the title bar and opening a
    // window doesn't, so it would grow by that much at every start.
    let size = if cfg!(target_os = "macos") {
        window.viewport_size()
    } else {
        bounds.size
    };
    Frame {
        screen: window.display(cx).and_then(|screen| id(screen.as_ref())),
        x: bounds.origin.x.as_f32(),
        y: bounds.origin.y.as_f32(),
        width: size.width.as_f32(),
        height: size.height.as_f32(),
        state,
    }
}

/// A window at a saved place, or in the middle of the main screen when that
/// place can no longer be seen.
pub fn options(title: &str, frame: &Frame, cx: &App) -> WindowOptions {
    let screens = cx.displays();
    let known: Vec<_> = screens.iter().map(|s| screen_frame(s.as_ref())).collect();
    let size = size(px(frame.width), px(frame.height));
    let (bounds, display_id) = if layout::fits(frame, &known) {
        let own = screens
            .iter()
            .find(|s| frame.screen.is_some() && id(s.as_ref()) == frame.screen);
        let bounds = Bounds::new(point(px(frame.x), px(frame.y)), size);
        (bounds, own.map(|s| s.id()))
    } else {
        let main = cx.primary_display().map(|s| s.id());
        (Bounds::centered(main, size, cx), main)
    };
    WindowOptions {
        window_bounds: Some(match frame.state {
            WindowState::Normal => WindowBounds::Windowed(bounds),
            WindowState::Maximized => WindowBounds::Maximized(bounds),
            WindowState::FullScreen => WindowBounds::Fullscreen(bounds),
        }),
        display_id,
        ..titled(title)
    }
}

pub fn titled(title: &str) -> WindowOptions {
    WindowOptions {
        titlebar: Some(TitlebarOptions {
            title: Some(title.to_owned().into()),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn id(screen: &dyn PlatformDisplay) -> Option<String> {
    screen.uuid().ok().map(|id| id.to_string())
}

fn screen_frame(screen: &dyn PlatformDisplay) -> Frame {
    let bounds = screen.bounds();
    Frame {
        screen: id(screen),
        x: bounds.origin.x.as_f32(),
        y: bounds.origin.y.as_f32(),
        width: bounds.size.width.as_f32(),
        height: bounds.size.height.as_f32(),
        state: WindowState::Normal,
    }
}
