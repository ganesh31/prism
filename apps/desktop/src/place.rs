//! Where windows are, and putting them back there.

use gpui_kit::{
    App, Bounds, PlatformDisplay, TitlebarOptions, Window, WindowBounds, WindowOptions, point, px,
    size,
};

use crate::layout::{self, Frame};

/// Where a window is now.
pub fn of(window: &Window, cx: &App) -> Frame {
    let origin = window.bounds().origin;
    // Its contents only: on macOS the bounds count the title bar and opening a
    // window doesn't, so it would grow by that much at every start.
    let size = window.viewport_size();
    Frame {
        screen: window.display(cx).and_then(|screen| id(screen.as_ref())),
        x: origin.x.as_f32(),
        y: origin.y.as_f32(),
        width: size.width.as_f32(),
        height: size.height.as_f32(),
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
        window_bounds: Some(WindowBounds::Windowed(bounds)),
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
    }
}
